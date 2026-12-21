use super::*;
use crate::desktop::accessibility::enable_desktop;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Firefox, Xvfb, a private D-Bus session and a built desktop MCP executable"]
async fn dense_document_prioritizes_main_content_over_sidebar() -> Result<()> {
    let runtime = private_browser_runtime()?;
    enable_desktop().await.map_err(anyhow::Error::msg)?;
    // A broad branch should remain useful without crowding out its sibling.
    // Mix repeated and unique names so deduplicating labels cannot solve this.
    let mut sidebar = String::new();
    for set in 0..8 {
        sidebar.push_str("<div role='group'>");
        for row in 0..8 {
            sidebar.push_str("<div role='group'>");
            for column in 0..8 {
                let label = if set % 2 == 0 {
                    "Sidebar option".to_owned()
                } else {
                    format!("Option {set}-{row}-{column}")
                };
                sidebar.push_str(&format!("<button aria-label='{label}'></button>"));
            }
            sidebar.push_str("</div>");
        }
        sidebar.push_str("</div>");
    }
    let mut main = r##"<main><h1>Discussions</h1>
        <article><h2><a href="#first">First discussion result</a></h2></article>
        <article><h2><a href="#second">Second discussion result</a></h2></article>
        <label>Filter discussions<input></label></main>"##
        .to_owned();
    for _ in 0..8 {
        main = format!("<div role='group'>{main}</div>");
    }
    let page = format!(
        "<!doctype html><title>Dense document fixture</title>
        <style>body{{display:grid;grid-template-columns:260px 1fr;gap:40px}}
        aside{{height:75vh;overflow:auto}} aside div{{font-size:0;line-height:0}}
        aside button{{width:25px;height:7px;padding:0;vertical-align:top}}
        </style><aside>{sidebar}</aside>{main}"
    );
    let fixture = Router::new().route("/", get(move || async move { Html(page) }));
    let mut firefox =
        FirefoxFixture::start(&runtime, fixture, "Dense document fixture", true).await?;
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
    let (controller, lease) = share_browser_fixture(Arc::new(sharing))?;
    controller.activity(lease.generation, "idle");
    let mut client = Adapter::start().await?;
    let document = timeout(WAIT, async {
        loop {
            let reply = client
                .tool_reply("inspect_window", json!({"document_only":true}))
                .await?;
            let result = &reply["structuredContent"];
            if result["status"] == "ok"
                && result["nodes"]
                    .as_array()
                    .is_some_and(|nodes| !nodes.is_empty())
            {
                break Ok::<_, anyhow::Error>(result.clone());
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("The dense document never published visible controls")??;
    let nodes = document["nodes"]
        .as_array()
        .context("missing document controls")?;
    let traversal = &document["traversal"];
    let visited = traversal["visited_nodes"]
        .as_u64()
        .context("missing visit count")?;
    let limit = traversal["node_limit"]
        .as_u64()
        .context("missing scan limit")?;
    assert!((1..=limit).contains(&visited));
    assert!(limit <= 4096 && nodes.len() <= 48);
    assert!(nodes.iter().any(|node| node["role"] == "button"));
    eprintln!("Dense document traversal: {}", document["traversal"]);
    let narrowed = client
        .tool_reply(
            "inspect_window",
            json!({"document_only":true,"query":"Filter discussions"}),
        )
        .await?;
    eprintln!("Dense document query: {}", narrowed["structuredContent"]);
    for name in [
        "First discussion result",
        "Second discussion result",
        "Filter discussions",
    ] {
        assert!(
            nodes
                .iter()
                .any(|node| node["name"] == name && node["ref"].is_string()),
            "missing {name}: {document}"
        );
    }
    let vertical = |name| {
        nodes
            .iter()
            .find(|node| node["name"] == name)
            .and_then(|node| node["bounds"]["y"].as_u64())
            .unwrap()
    };
    assert!(vertical("First discussion result") < vertical("Second discussion result"));
    assert_eq!(document["coverage"], "partial", "{document}");
    client.finish().await?;
    firefox.browser.kill().await?;
    Ok(())
}

// A role-filtered Collection may omit a foreign plug. The ownership scan
// must inspect the host's children whenever the host can expose a match.
async fn check_embedded_provider_boundary() -> Result<()> {
    use crate::desktop::accessibility::{INCOMPLETE_TREE, ObjectRef, SHOWING, Tree, VISIBLE};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use zbus::{Connection, zvariant::OwnedObjectPath};

    struct Host {
        showing: Arc<AtomicBool>,
        children: Vec<ObjectRef>,
        reads: Arc<AtomicUsize>,
    }
    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl Host {
        fn get_role(&self) -> u32 {
            20
        }
        fn get_state(&self) -> Vec<u32> {
            vec![
                if self.showing.load(Ordering::SeqCst) {
                    (1 << SHOWING) | (1 << VISIBLE)
                } else {
                    0
                },
                0,
            ]
        }
        fn get_children(&self) -> Vec<ObjectRef> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.children.clone()
        }
    }
    let bus = Connection::session().await?;
    let owner = bus
        .unique_name()
        .context("missing provider bus owner")?
        .to_string();
    let window = OwnedObjectPath::try_from("/window")?;
    let host = OwnedObjectPath::try_from("/host")?;
    let showing = Arc::new(AtomicBool::new(true));
    let reads = Arc::new(AtomicUsize::new(0));
    bus.object_server()
        .at(
            window.clone(),
            Host {
                showing: Arc::new(AtomicBool::new(true)),
                children: vec![(owner.clone(), host.clone())],
                reads: Arc::default(),
            },
        )
        .await?;
    bus.object_server()
        .at(
            host,
            Host {
                showing: showing.clone(),
                reads: reads.clone(),
                children: vec![(":2.999".to_owned(), OwnedObjectPath::try_from("/foreign")?)],
            },
        )
        .await?;
    let tree = Tree {
        bus: Connection::session().await?,
        application: owner,
    };
    assert_eq!(
        tree.check_tree_ownership(&window).await.unwrap_err(),
        INCOMPLETE_TREE
    );
    showing.store(false, Ordering::SeqCst);
    tree.check_tree_ownership(&window)
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires GTK, Firefox, Xvfb, a private D-Bus session and the desktop executable"]
async fn large_article_named_controls_over_stdio() -> Result<()> {
    let runtime = private_browser_runtime()?;
    check_embedded_provider_boundary().await?;
    enable_desktop().await.map_err(anyhow::Error::msg)?;
    // The below-fold references are exposed to AT-SPI. The complete native
    // document exceeds the ownership walk's node budget, as a long article does.
    let article = format!(
        r##"<!doctype html><title>Large article fixture</title>
        <input aria-label="Search articles">
        <a href="#chosen" onclick="fetch('/activated',{{method:'POST'}})">Featured topic</a>
        <button>Choose</button><button>Choose</button>
        <div style="height:200vh"></div>
        <section><a href="#wrong">Featured topic</a>{}</section>"##,
        "<p>Reference <a href='#details'>Details</a></p>".repeat(4_200)
    );
    let (observed, mut updates) = mpsc::unbounded_channel();
    let fixture = Router::new()
        .route("/", get(move || async move { Html(article) }))
        .route(
            "/activated",
            post(move || async move {
                let _ = observed.send(());
                StatusCode::NO_CONTENT
            }),
        );
    let mut firefox =
        FirefoxFixture::start(&runtime, fixture, "Large article fixture", true).await?;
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
    let (controller, lease) = share_browser_fixture(Arc::new(sharing))?;
    controller.activity(lease.generation, "idle");
    let mut client = Adapter::start().await?;
    // Wait for the browser to publish the document before testing exact lookup.
    timeout(WAIT, async {
        loop {
            let reply = client
                .tool_reply(
                    "describe_screen",
                    json!({"control":{"name":"Search articles"}}),
                )
                .await?;
            let data = &reply["structuredContent"];
            if data["status"] == "matched" {
                break Ok::<_, anyhow::Error>(());
            }
            ensure!(
                data["status"] == "not_found" || data["status"] == "unavailable",
                "{data}"
            );
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("The search field never resolved on the large article")??;
    for (name, args) in [
        ("overview", json!({})),
        ("query", json!({"query":"Search articles"})),
    ] {
        let mut elapsed = Vec::new();
        for _ in 0..20 {
            let start = tokio::time::Instant::now();
            let reply = client.tool("inspect_window", args.clone()).await?;
            elapsed.push(start.elapsed());
            let result = &reply["structuredContent"];
            assert_eq!(result["coverage"], "partial", "{result}");
            assert!(
                result["nodes"].as_array().unwrap().iter().any(|node| {
                    node["name"] == "Search articles" && node["role"] == "text_field"
                }),
                "{result}"
            );
        }
        elapsed.sort_unstable();
        eprintln!(
            "Large article {name} (20 samples): median {:?}, p95 {:?}",
            (elapsed[9] + elapsed[10]) / 2,
            elapsed[18],
        );
    }
    let status = client.tool("desktop_status", json!({})).await?;
    assert_eq!(
        status["structuredContent"]["supports_document_inspection"],
        true
    );
    let document = client
        .tool("inspect_window", json!({"document_only":true}))
        .await?;
    let document = &document["structuredContent"];
    assert_eq!(document["document_only"], true, "{document}");
    assert_eq!(document["coverage"], "partial", "{document}");
    let page_nodes = document["nodes"]
        .as_array()
        .context("missing page controls")?;
    let field = page_nodes
        .iter()
        .find(|node| node["name"] == "Search articles" && node["role"] == "text_field")
        .context("missing document search field")?;
    assert!(page_nodes.iter().all(|node| node["role"] != "tab"
        && node["name"] != "Browser tabs"
        && node["name"] != "Navigation"));
    let refreshed = client
        .tool(
            "inspect_window",
            json!({"document_only":true,"within_ref":field["ref"]}),
        )
        .await?;
    assert_eq!(
        refreshed["structuredContent"]["nodes"][0]["ref"], field["ref"],
        "{refreshed}"
    );
    let session = &status["structuredContent"]["session_id"];
    let duplicate = client
        .tool_reply(
            "click_accessible",
            json!({
                "session_id":session, "control":{"name":"Choose","role":"button"}
            }),
        )
        .await?;
    assert_eq!(
        duplicate["structuredContent"]["status"], "ambiguous",
        "{duplicate}"
    );
    assert_eq!(
        duplicate["structuredContent"]["input_dispatch"],
        "not_dispatched"
    );
    let activation = client
        .tool(
            "click_accessible",
            json!({
                "session_id":session, "control":{"name":"Featured topic","role":"link"}
            }),
        )
        .await?;
    assert_eq!(
        activation["structuredContent"]["input_dispatch"],
        "dispatched"
    );
    timeout(WAIT, updates.recv())
        .await?
        .context("The visible link was not activated")?;
    client.finish().await?;
    firefox.browser.kill().await?;
    Ok(())
}
