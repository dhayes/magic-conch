use std::{env, net::TcpListener, path::PathBuf, process::Stdio, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, ensure};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{ChildStdin, ChildStdout, Command},
    sync::{Semaphore, SemaphorePermit, watch},
    time::{sleep, timeout},
};

use super::{Controller, ModelSetup};
use crate::ollama::{LinuxModelPeer, MODEL, Ollama};

const PULL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_PULL_LINE_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum VisionModel {
    Small,
    #[default]
    Medium,
    Large,
}

impl VisionModel {
    pub(super) const ALL: [Self; 3] = [Self::Small, Self::Medium, Self::Large];

    fn tag(self) -> &'static str {
        match self {
            Self::Small => "qwen3-vl:2b-instruct",
            Self::Medium => MODEL,
            Self::Large => "qwen3-vl:8b-instruct",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Small => "Qwen3-VL 2B · 1.9 GB",
            Self::Medium => "Qwen3-VL 4B · 3.3 GB",
            Self::Large => "Qwen3-VL 8B · 6.2 GB",
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Preferences {
    pub(super) enabled: bool,
    pub(super) model: VisionModel,
    pub(super) emulate_human_navigation: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            enabled: false,
            model: VisionModel::default(),
            emulate_human_navigation: true,
        }
    }
}

impl Preferences {
    pub(super) fn load() -> Result<Self> {
        match std::fs::read(Self::path()?) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn save(self) -> Result<()> {
        let path = Self::path()?;
        std::fs::create_dir_all(path.parent().context("Missing preferences directory")?)?;
        gtk4::glib::file_set_contents(path, &serde_json::to_vec(&self)?)?;
        Ok(())
    }

    fn path() -> Result<PathBuf> {
        let directory = gtk4::glib::user_config_dir();
        ensure!(
            directory.is_absolute(),
            "Cannot locate the user's configuration directory"
        );
        Ok(directory.join("linux-desktop-mcp/descriptions.json"))
    }
}

impl ModelSetup {
    // Publish the durable choice in the same critical section as the state change.
    pub(super) fn queue_preferences(&mut self, enabled: bool) {
        self.preferences.enabled = enabled;
        self.save_preferences();
    }

    pub(super) fn set_emulate_human_navigation(&mut self, enabled: bool) {
        self.preferences.emulate_human_navigation = enabled;
        self.save_preferences();
    }

    fn save_preferences(&mut self) {
        self.persistence_error = None;
        if let Some(updates) = &self.preference_updates {
            updates.send_modify(|(revision, preferences)| {
                *revision += 1;
                *preferences = self.preferences;
            });
        }
    }
}

impl Controller {
    pub(super) fn start_preference_writer(
        self: &Arc<Self>,
        runtime: &tokio::runtime::Handle,
        save: impl Fn(Preferences) -> Result<()> + Send + Sync + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let (updates, mut pending) = watch::channel((0, Preferences::default()));
        self.model.lock().unwrap().preference_updates = Some(updates);
        let controller = Arc::downgrade(self);
        let save = Arc::new(save);
        runtime.spawn(async move {
            // At most one write is in flight and one more choice is pending.
            while pending.changed().await.is_ok() {
                let (revision, preferences) = *pending.borrow_and_update();
                let save = save.clone();
                let result = tokio::task::spawn_blocking(move || save(preferences))
                    .await
                    .unwrap_or_else(|error| Err(error.into()));
                if let Some(controller) = controller.upgrade() {
                    let mut setup = controller.model.lock().unwrap();
                    if setup
                        .preference_updates
                        .as_ref()
                        .is_some_and(|updates| updates.borrow().0 == revision)
                    {
                        setup.persistence_error = result
                            .err()
                            .map(|error| format!("Could not save panel preferences: {error}"));
                    }
                }
            }
        })
    }

    pub(super) async fn stop_owned_model(&self) -> bool {
        // Release the lifetime pipe before waiting for the supervisor to reap its children.
        self.reset_model(super::ModelState::Disabled);
        timeout(Duration::from_secs(2), OwnedRuntime::reserve())
            .await
            .is_ok()
    }
}

#[derive(Clone)]
pub(super) struct Model {
    pub(super) child: Arc<OwnedRuntime>,
    pub(super) ollama: Ollama,
    pub(super) port: u16,
}

pub(super) struct OwnedRuntime {
    // Closing the last writer tells the independent supervisor to reap its process tree.
    _owner: ChildStdin,
    pub(super) stopped: watch::Receiver<Option<String>>,
}

impl OwnedRuntime {
    pub(super) async fn reserve() -> SemaphorePermit<'static> {
        static PRIVATE_RUNTIME: Semaphore = Semaphore::const_new(1);
        PRIVATE_RUNTIME
            .acquire()
            .await
            .expect("runtime semaphore is never closed")
    }

    #[cfg(test)]
    pub(super) async fn test_supervisor(command: &mut Command) -> std::io::Result<Self> {
        Self::spawn(command, Self::reserve().await).map(|(runtime, _)| runtime)
    }

    fn spawn(
        supervisor: &mut Command,
        permit: SemaphorePermit<'static>,
    ) -> std::io::Result<(Self, ChildStdout)> {
        let mut process = supervisor
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let owner = process.stdin.take().expect("supervisor stdin was piped");
        let identity = process.stdout.take().expect("supervisor stdout was piped");
        let (send, stopped) = watch::channel(None);
        tokio::spawn(async move {
            let status = process.wait().await;
            // The supervisor exits only after all its Ollama descendants are gone.
            // A replacement must wait even when the original setup task was cancelled.
            drop(permit);
            let message = match status {
                Ok(status) => {
                    format!("Local Ollama stopped ({status}). Select setup to restart it.")
                }
                Err(error) => {
                    format!("Lost contact with local Ollama ({error}). Select setup to restart it.")
                }
            };
            send.send_replace(Some(message));
        });
        Ok((
            Self {
                _owner: owner,
                stopped,
            },
            identity,
        ))
    }
}

impl Model {
    pub(super) async fn start(model: VisionModel) -> Result<Self> {
        let client = http()?;
        crate::ollama_supervisor::check_process_tree_support()?;
        let exe = env::current_exe()?;
        let executable = [
            exe.with_file_name("ollama").join("bin/ollama"),
            exe.with_file_name("ollama"),
        ]
        .into_iter()
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from("ollama"));
        let data = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
            .context("Cannot locate the application's data directory")?;
        let data = data.join("linux-desktop-mcp");
        std::fs::create_dir_all(&data)?;
        let permit = OwnedRuntime::reserve().await;
        let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let mut command = super::helper_command();
        command
            .arg("--supervise-ollama")
            .arg(executable)
            .env("OLLAMA_HOST", format!("127.0.0.1:{port}"))
            .env("OLLAMA_MODELS", data.join("models"))
            .env("OLLAMA_NO_CLOUD", "1")
            .env("OLLAMA_DEBUG_LOG_REQUESTS", "false")
            .env(
                "OLLAMA_IGPU_ENABLE",
                env::var_os("OLLAMA_IGPU_ENABLE").unwrap_or_else(|| "1".into()),
            )
            .env("HOME", &data)
            .stderr(Stdio::null());
        let (child, identity) = OwnedRuntime::spawn(&mut command, permit)
            .context("Could not start Ollama. The desktop build needs the Ollama executable alongside it or on PATH.")?;
        let peer = timeout(Duration::from_secs(20), async {
            let pid = BufReader::new(identity)
                .take(16)
                .lines()
                .next_line()
                .await?
                .and_then(|pid| pid.parse().ok())
                .filter(|&pid: &u32| pid > 0)
                .context("Ollama supervisor did not identify its child process")?;
            let peer = LinuxModelPeer::new(pid).await?;
            loop {
                ensure!(
                    child.stopped.borrow().is_none(),
                    "The private Ollama runtime exited during startup"
                );
                if peer.owns_socket(port, None).await? && available(&client, port).await {
                    break Ok::<_, anyhow::Error>(peer);
                }
                sleep(Duration::from_millis(150)).await;
            }
        })
        .await
        .context("Timed out starting local Ollama")??;
        let ollama = Ollama::new(port, Duration::from_secs(120))?
            .with_linux_panel_model(model.tag())
            .with_linux_peer(peer);
        Ok(Self {
            child: Arc::new(child),
            ollama,
            port,
        })
    }

    pub(super) fn for_model(&self, model: VisionModel) -> Ollama {
        self.ollama.clone().with_linux_panel_model(model.tag())
    }
}

async fn bounded_json<T: serde::de::DeserializeOwned>(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<T> {
    ensure!(
        response
            .content_length()
            .is_none_or(|len| len <= limit as u64),
        "Ollama response exceeds the byte limit"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "Ollama response exceeds the byte limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

async fn available(client: &Client, port: u16) -> bool {
    async {
        let response = client
            .get(format!("http://127.0.0.1:{port}/api/version"))
            .timeout(Duration::from_secs(1))
            .send()
            .await?
            .error_for_status()?;
        let version: serde_json::Value = bounded_json(response, 4096).await?;
        Ok::<_, anyhow::Error>(version["version"].as_str().is_some_and(|s| !s.is_empty()))
    }
    .await
    .unwrap_or(false)
}

#[derive(Deserialize)]
struct Progress {
    status: Option<String>,
    total: Option<u64>,
    completed: Option<u64>,
    error: Option<String>,
}

pub(super) async fn pull(port: u16, model: VisionModel, report: impl FnMut(String)) -> Result<()> {
    pull_with_idle_timeout(port, model, report, PULL_IDLE_TIMEOUT).await
}

async fn pull_with_idle_timeout(
    port: u16,
    model: VisionModel,
    mut report: impl FnMut(String),
    idle_timeout: Duration,
) -> Result<()> {
    const STALLED: &str =
        "Local Ollama stopped responding during model download. Try again to resume.";
    let request = http()?
        .post(format!("http://127.0.0.1:{port}/api/pull"))
        .json(&json!({"model": model.tag(), "stream": true}));
    let mut response = timeout(idle_timeout, request.send())
        .await
        .context(STALLED)??
        .error_for_status()?;
    let mut pending = Vec::new();
    while let Some(chunk) = timeout(idle_timeout, response.chunk())
        .await
        .context(STALLED)??
    {
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            let line = part.strip_suffix(b"\n");
            let content = line.unwrap_or(part);
            ensure!(
                content.len() <= MAX_PULL_LINE_BYTES - pending.len(),
                "Ollama returned an oversized download response line"
            );
            pending.extend_from_slice(content);
            if line.is_some() {
                if report_progress(&pending, &mut report)? {
                    return Ok(());
                }
                pending.clear();
            }
        }
    }
    if !pending.is_empty() && report_progress(&pending, &mut report)? {
        return Ok(());
    }
    anyhow::bail!("Ollama ended the download before reporting success")
}

fn report_progress(line: &[u8], report: &mut impl FnMut(String)) -> Result<bool> {
    let entry: Progress =
        serde_json::from_slice(line).context("Ollama returned an invalid download response")?;
    ensure!(entry.error.is_none(), "Ollama could not download the model");
    let stage = entry
        .status
        .filter(|stage| !stage.trim().is_empty())
        .context("Ollama returned a download response without a status")?;
    if stage == "success" {
        report(stage);
        return Ok(true);
    }
    match (entry.completed, entry.total) {
        (Some(done), Some(total)) if total > 0 => {
            report(format!(
                "Downloading vision model: {:.0}%",
                (done as f64 / total as f64) * 100.0
            ));
        }
        _ => report(stage),
    }
    Ok(false)
}

fn http() -> Result<Client> {
    Ok(Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .build()?)
}

#[derive(Deserialize)]
struct Tags {
    models: Vec<Tag>,
}

#[derive(Deserialize)]
struct Tag {
    name: String,
}

pub(super) async fn installed(port: u16, model: VisionModel) -> Result<bool> {
    let response = http()?
        .get(format!("http://127.0.0.1:{port}/api/tags"))
        .timeout(Duration::from_secs(5))
        .send()
        .await?
        .error_for_status()?;
    let tags: Tags = bounded_json(response, 1024 * 1024).await?;
    Ok(tags.models.iter().any(|tag| tag.name == model.tag()))
}

#[cfg(test)]
mod tests {
    use axum::{
        Json, Router,
        body::{Body, Bytes},
        routing::{get, post},
    };
    use futures_util::{StreamExt, stream};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn old_preferences_default_to_human_navigation_and_explicit_choice_round_trips() {
        let mut prefs: Preferences =
            serde_json::from_str(r#"{"enabled":true,"model":"large"}"#).unwrap();
        assert!(prefs.emulate_human_navigation);
        prefs.emulate_human_navigation = false;
        let stored: Preferences =
            serde_json::from_slice(&serde_json::to_vec(&prefs).unwrap()).unwrap();
        assert!(stored.enabled);
        assert!(matches!(stored.model, VisionModel::Large));
        assert!(!stored.emulate_human_navigation);
    }

    #[tokio::test]
    async fn held_preference_write_cannot_block_stop_or_overwrite_a_later_choice() {
        let controller = Arc::new(Controller::new());
        let (started, mut writes) = tokio::sync::mpsc::unbounded_channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(gate);
        let writer =
            controller.start_preference_writer(&tokio::runtime::Handle::current(), move |prefs| {
                started.send(prefs.enabled).unwrap();
                gate.lock().unwrap().recv_timeout(Duration::from_secs(5))?;
                anyhow::bail!("fixture write failed ({})", prefs.enabled);
            });
        let mut lease = controller
            .begin(crate::input::InputPace::Immediate)
            .unwrap();
        controller.model.lock().unwrap().queue_preferences(true);
        assert_eq!(writes.recv().await, Some(true));

        // Stop and a new durable choice must complete while the old write is held.
        controller.revoke(Some(lease.generation), "Stop sharing");
        lease.revoked().await;
        assert_eq!(
            controller.status().structured_content.unwrap()["status"],
            "disconnected"
        );
        controller.disable_descriptions();
        assert!(controller.local_model().is_err());
        release.send(()).unwrap();
        assert_eq!(writes.recv().await, Some(false));
        assert!(controller.model.lock().unwrap().persistence_error.is_none());

        release.send(()).unwrap();
        timeout(Duration::from_secs(2), async {
            loop {
                if controller
                    .model
                    .lock()
                    .unwrap()
                    .persistence_error
                    .as_deref()
                    .is_some_and(|error| error.contains("fixture write failed (false)"))
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        controller.model.lock().unwrap().preference_updates.take();
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_releases_ready_supervisor_before_waiting() {
        let controller = Controller::new();
        let mut fixture = Command::new("sh");
        fixture.args(["-c", "cat >/dev/null"]);
        let child = OwnedRuntime::test_supervisor(&mut fixture).await.unwrap();
        let mut stopped = child.stopped.clone();
        controller.model.lock().unwrap().runtime = Some(Model {
            child: Arc::new(child),
            port: 1,
            ollama: Ollama::new(1, Duration::from_secs(1)).unwrap(),
        });
        assert!(controller.stop_owned_model().await);
        assert!(stopped.wait_for(Option::is_some).await.unwrap().is_some());
        assert!(controller.model.lock().unwrap().runtime.is_none());
    }

    #[tokio::test]
    async fn rapid_replacements_wait_for_previous_supervisor_cleanup() {
        use tokio::io::AsyncWriteExt;

        // Hold the first supervisor in cleanup after it sees EOF. The peer closes on
        // test failure, and the timeout also bounds the lifetime of the fixture.
        let gate = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut first = Command::new("python3");
        first.args([
            "-I", "-c",
            "import socket, sys; sys.stdin.buffer.read(); s = socket.create_connection(('127.0.0.1', int(sys.argv[1])), 5); s.recv(1)",
            &gate.local_addr().unwrap().port().to_string(),
        ]);
        let owner = OwnedRuntime::test_supervisor(&mut first).await.unwrap();
        let second =
            tokio::spawn(async { OwnedRuntime::test_supervisor(&mut Command::new("false")).await });
        tokio::task::yield_now().await;
        drop(owner);
        second.abort();
        let _ = second.await;
        let (mut cleanup, _) = timeout(Duration::from_secs(5), gate.accept())
            .await
            .unwrap()
            .unwrap();
        let mut third = Command::new("false");
        let pending = OwnedRuntime::test_supervisor(&mut third);
        tokio::pin!(pending);
        assert!(
            timeout(Duration::from_millis(50), &mut pending)
                .await
                .is_err()
        );
        cleanup.write_all(b"1").await.unwrap();
        timeout(Duration::from_secs(5), pending)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn panel_preload_and_descriptions_extend_model_residency() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
        let router = Router::new().route(
            "/api/chat",
            post(move |Json(body): Json<serde_json::Value>| async move {
                let preload = body.get("messages").is_none();
                requests.send(body).unwrap();
                if preload {
                    Json(json!({"done_reason": "load"}))
                } else {
                    Json(json!({"message": {"content": json!({
                        "summary": "An editor window",
                        "visible_text": [],
                        "controls": [],
                        "uncertainties": []
                    }).to_string()}}))
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let peer = LinuxModelPeer::new(std::process::id()).await.unwrap();
        let model = Ollama::new(port, Duration::from_secs(2))
            .unwrap()
            .with_linux_peer(peer)
            .with_linux_panel_model(VisionModel::Small.tag());

        model.preload().await.unwrap();
        let preload = received.try_recv().unwrap();
        assert_eq!(
            preload,
            json!({"model": VisionModel::Small.tag(), "stream": false, "keep_alive": "30m"})
        );

        model.describe("frame", b"image").await.unwrap();
        let description = received.try_recv().unwrap();
        assert_eq!(description["model"], VisionModel::Small.tag());
        assert_eq!(description["keep_alive"], "30m");
        assert_eq!(description["messages"][0]["images"][0], "aW1hZ2U=");
        server.abort();
    }

    #[tokio::test]
    async fn metadata_limits_apply_even_without_content_length() {
        fn padded_json(body: &'static [u8], padding: usize) -> Body {
            Body::from_stream(stream::iter([
                Ok::<_, std::io::Error>(Bytes::from_static(body)),
                Ok(Bytes::from(vec![b' '; padding])),
            ]))
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = Router::new()
            .route(
                "/api/version",
                get(|| async { padded_json(br#"{"version":"1"}"#, 4096) }),
            )
            .route(
                "/api/tags",
                get(|| async { padded_json(br#"{"models":[]}"#, 1024 * 1024) }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        assert!(!available(&http().unwrap(), port).await);
        assert!(
            installed(port, VisionModel::Small)
                .await
                .unwrap_err()
                .to_string()
                .contains("byte limit")
        );
        server.abort();
    }

    #[tokio::test]
    async fn cached_model_check_and_download_progress_use_local_api() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = Router::new()
            .route(
                "/api/tags",
                get(|| async { Json(json!({"models": [{"name": VisionModel::Small.tag()}]})) }),
            )
            .route(
                "/api/pull",
                post(|Json(body): Json<serde_json::Value>| async move {
                    assert_eq!(body["model"], VisionModel::Small.tag());
                    assert_eq!(body["stream"], true);
                    concat!(
                        "{\"status\":\"downloading\",\"total\":100,\"completed\":30}\n",
                        "{\"status\":\"success\"}"
                    )
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        assert!(installed(port, VisionModel::Small).await.unwrap());
        assert!(!installed(port, VisionModel::Large).await.unwrap());
        let mut progress = Vec::new();
        pull(port, VisionModel::Small, |status| progress.push(status))
            .await
            .unwrap();
        assert_eq!(progress, ["Downloading vision model: 30%", "success"]);
        server.abort();
    }

    #[tokio::test]
    async fn stalled_download_returns_an_error_after_reporting_progress() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = Router::new().route(
            "/api/pull",
            post(|| async {
                Body::from_stream(
                    stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(
                        b"{\"status\":\"downloading\",\"total\":100,\"completed\":30}\n",
                    ))])
                    .chain(stream::pending()),
                )
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut progress = Vec::new();
        let error = pull_with_idle_timeout(
            port,
            VisionModel::Medium,
            |status| progress.push(status),
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert_eq!(progress, ["Downloading vision model: 30%"]);
        assert!(error.to_string().contains("stopped responding"));
        server.abort();
    }

    #[tokio::test]
    async fn terminal_success_finishes_even_if_the_connection_stays_open() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = Router::new().route(
            "/api/pull",
            post(|| async {
                Body::from_stream(
                    stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(
                        b"{\"status\":\"success\"}\n",
                    ))])
                    .chain(stream::pending()),
                )
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut progress = Vec::new();
        pull_with_idle_timeout(
            port,
            VisionModel::Medium,
            |status| progress.push(status),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(progress, ["success"]);
        server.abort();
    }

    #[tokio::test]
    async fn oversized_download_line_cannot_report_success() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = Router::new().route(
            "/api/pull",
            post(|| async {
                format!(
                    "{{\"status\":\"success\",\"padding\":\"{}\"}}\n",
                    "x".repeat(MAX_PULL_LINE_BYTES)
                )
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let error = pull_with_idle_timeout(
            port,
            VisionModel::Medium,
            |_| panic!("Oversized progress must not reach the panel"),
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("oversized download response line")
        );
        server.abort();
    }
}
