use std::{env, io, time::Duration};

#[cfg(feature = "macos")]
use std::num::NonZeroU16;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Client, StatusCode};
use rmcp::schemars::{self, JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const MODEL: &str = "qwen3-vl:4b-instruct";
const MODEL_ENV: &str = "DESKTOP_MCP_OLLAMA_MODEL";
const MAX_RESPONSE_BYTES: usize = 32 * 1024;
const PROMPT: &str = include_str!("prompts/screen-description.txt");
const SMALL_MODEL_PROMPT: &str = include_str!("prompts/screen-description-small.txt");
const QUESTION_PROMPT: &str = include_str!("prompts/screen-question.txt");
const LOCATE_PROMPT: &str = include_str!("prompts/screen-locate.txt");
const MAX_ANSWER_CHARS: usize = 240;
#[cfg(all(target_os = "linux", feature = "desktop"))]
const PANEL_KEEP_ALIVE: &str = "30m";

#[derive(Clone)]
pub(crate) struct Ollama {
    client: Client,
    port: u16,
    model: String,
    keep_alive: Option<&'static str>,
    #[cfg(any(
        all(target_os = "linux", feature = "desktop"),
        all(target_os = "macos", feature = "macos"),
    ))]
    timeout: Duration,
    #[cfg(all(target_os = "macos", feature = "macos"))]
    macos_process: Option<(u32, u64)>,
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    linux_peer: Option<LinuxModelPeer>,
}

#[derive(Serialize)]
pub(crate) struct ScreenDescription<'a> {
    frame_id: &'a str,
    coverage: Coverage,
    #[serde(flatten)]
    observed: Observation,
}

#[derive(Serialize)]
struct Coverage {
    scope: &'static str,
    text_is_excerpted: bool,
    control_limit_reached: bool,
    text_limit_reached: bool,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Observation {
    summary: String,
    #[schemars(length(max = 6), inner(length(max = 60)))]
    visible_text: Vec<String>,
    #[schemars(length(max = 6))]
    controls: Vec<Control>,
    #[schemars(length(max = 2))]
    uncertainties: Vec<String>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Control {
    label: String,
    role: String,
    state: ControlState,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ControlState {
    Enabled,
    Disabled,
    Unknown,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum FocusedAnswer {
    Answered { answer: String },
    Unknown {},
    Ambiguous {},
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum LocateAnswer {
    Located {
        target: String,
        x: i64,
        y: i64,
        bounds: Option<NormalizedBounds>,
    },
    Unknown {},
    Ambiguous {},
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NormalizedBounds {
    pub(crate) left: i64,
    pub(crate) top: i64,
    pub(crate) right: i64,
    pub(crate) bottom: i64,
}

#[derive(Deserialize)]
struct ChatResponse {
    message: ChatMessage,
    #[serde(default)]
    done_reason: Option<String>,
}

#[derive(Deserialize)]
struct ChatMessage {
    content: String,
}

pub(crate) fn image_message(content: &str, png: &[u8]) -> Value {
    Value::from_iter([
        ("role", Value::from("user")),
        ("content", content.into()),
        ("images", [STANDARD.encode(png)].into()),
    ])
}

impl Ollama {
    // A stdio process has one fixture configuration. Keep the HTTP client for
    // reuse, and read model settings only when a request actually needs them.
    pub(crate) fn for_fixture() -> Result<&'static Self, String> {
        static MODEL_CLIENT: std::sync::OnceLock<Result<Ollama, String>> =
            std::sync::OnceLock::new();
        MODEL_CLIENT
            .get_or_init(|| Self::from_env().map_err(|error| error.to_string()))
            .as_ref()
            .map_err(Clone::clone)
    }

    pub(crate) fn from_env() -> Result<Self, Box<dyn std::error::Error>> {
        let port = Self::configured_port()?;
        let timeout_ms = positive_env::<u64>("LINUX_DESKTOP_MCP_OLLAMA_TIMEOUT_MS", 120_000)?;
        let mut ollama = Self::new(port, Duration::from_millis(timeout_ms))?;
        match env::var(MODEL_ENV) {
            Ok(model) if valid_model_name(&model) => ollama.model = model,
            Err(env::VarError::NotPresent) => (),
            _ => return Err(format!("{MODEL_ENV} must be a valid Ollama model name.").into()),
        }
        Ok(ollama)
    }

    pub(crate) fn configured_port() -> io::Result<u16> {
        positive_env("LINUX_DESKTOP_MCP_OLLAMA_PORT", 11434)
    }

    pub(crate) fn new(port: u16, timeout: Duration) -> Result<Self, reqwest::Error> {
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()?;
        Ok(Self {
            client,
            port,
            model: MODEL.to_owned(),
            keep_alive: None,
            #[cfg(all(target_os = "linux", feature = "desktop"))]
            linux_peer: None,
            #[cfg(any(
                all(target_os = "linux", feature = "desktop"),
                all(target_os = "macos", feature = "macos"),
            ))]
            timeout,
            #[cfg(all(target_os = "macos", feature = "macos"))]
            macos_process: None,
        })
    }

    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(crate) fn with_linux_panel_model(mut self, model: &str) -> Self {
        self.model = model.to_owned();
        self.keep_alive = Some(PANEL_KEEP_ALIVE);
        self
    }

    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(crate) fn with_linux_peer(mut self, peer: LinuxModelPeer) -> Self {
        self.linux_peer = Some(peer);
        self
    }

    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(crate) async fn check_private_listener(&self) -> io::Result<()> {
        if let Some(peer) = self.linux_peer
            && !peer.owns_socket(self.port, None).await?
        {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "Local Ollama listener changed",
            ));
        }
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(crate) async fn preload(&self) -> Result<(), reqwest::Error> {
        self.chat_request(json!({}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    #[cfg(feature = "macos")]
    pub(crate) fn with_panel_settings(
        &self,
        port: Option<NonZeroU16>,
        model: Option<String>,
    ) -> Self {
        let mut settings = self.clone();
        if let Some(port) = port {
            settings.port = port.get();
        }
        if let Some(model) = model {
            settings.model = model;
        }
        settings
    }

    #[cfg(feature = "macos")]
    pub(crate) fn with_macos_process(self, pid: u32, instance: u64) -> Self {
        #[cfg(target_os = "macos")]
        {
            let mut model = self;
            model.macos_process = Some((pid, instance));
            model
        }
        #[cfg(not(target_os = "macos"))]
        {
            // Portable adapter tests use an injected panel and a fixture HTTP service.
            let _ = (pid, instance);
            self
        }
    }

    pub(crate) async fn describe<'a>(
        &self,
        frame_id: &'a str,
        image: &[u8],
    ) -> Result<ScreenDescription<'a>, String> {
        let small_model = self.model == "qwen3-vl:2b-instruct";
        let (prompt, options) = if small_model {
            (
                SMALL_MODEL_PROMPT,
                json!({"temperature":0,"num_predict":448,"repeat_penalty":1.08}),
            )
        } else {
            (PROMPT, default_chat_options())
        };
        let observed: Observation = self
            .chat_with_options(
                vec![image_message(prompt.trim_end(), image)],
                schema_for!(Observation),
                options,
            )
            .await?;
        if observed.summary.trim().is_empty() {
            return Err("The screen summary was empty. Use screenshot.".into());
        }
        if observed.controls.len() > 6
            || observed.visible_text.len() > 6
            || observed
                .visible_text
                .iter()
                .any(|text| text.chars().count() > 60)
            || observed.uncertainties.len() > 2
        {
            return Err(
                "The screen description exceeded the supported limits. Use screenshot.".into(),
            );
        }
        Ok(ScreenDescription {
            frame_id,
            coverage: Coverage {
                scope: "selective_overview",
                text_is_excerpted: true,
                control_limit_reached: observed.controls.len() >= 6,
                text_limit_reached: observed.visible_text.len() >= 6,
            },
            observed,
        })
    }

    pub(crate) async fn answer(
        &self,
        question: &str,
        image: &[u8],
    ) -> Result<FocusedAnswer, String> {
        let result = self
            .chat_with_options(
                vec![
                    json!({"role": "system", "content": QUESTION_PROMPT.trim_end()}),
                    image_message(question, image),
                ],
                // A flat schema works with the bundled runner's constrained decoder.
                // FocusedAnswer still enforces the status-dependent fields when parsing.
                schemars::json_schema!({
                    "type": "object",
                    "properties": {
                        "status": {"enum": ["answered", "unknown", "ambiguous"]},
                        "answer": {"type": "string", "minLength": 1, "maxLength": MAX_ANSWER_CHARS},
                    },
                    "required": ["status"],
                    "additionalProperties": false,
                }),
                json!({"temperature": 0, "num_predict": 128}),
            )
            .await?;
        if let FocusedAnswer::Answered { answer } = &result
            && (answer.trim().is_empty() || answer.chars().count() > MAX_ANSWER_CHARS)
        {
            return Err("The visual answer exceeded the supported length. Use screenshot.".into());
        }
        Ok(result)
    }

    pub(crate) async fn structured_chat<T: serde::de::DeserializeOwned>(
        &self,
        messages: Vec<serde_json::Value>,
        schema: schemars::Schema,
    ) -> Result<T, String> {
        self.chat_with_options(messages, schema, default_chat_options())
            .await
    }

    pub(crate) async fn locate(&self, target: &str, image: &[u8]) -> Result<LocateAnswer, String> {
        let answer = self
            .chat_with_options(
                vec![
                    json!({"role": "system", "content": LOCATE_PROMPT.trim_end()}),
                    image_message(target, image),
                ],
                schemars::json_schema!({
                    "type": "object",
                    "properties": {
                        "status": {"enum": ["located", "unknown", "ambiguous"]},
                        "target": {"type": "string", "minLength": 1, "maxLength": MAX_ANSWER_CHARS},
                        "x": {"type": "integer", "minimum": 0, "maximum": 1000},
                        "y": {"type": "integer", "minimum": 0, "maximum": 1000},
                        "bounds": {
                            "type": "object",
                            "properties": {
                                "left": {"type": "integer", "minimum": 0, "maximum": 1000},
                                "top": {"type": "integer", "minimum": 0, "maximum": 1000},
                                "right": {"type": "integer", "minimum": 0, "maximum": 1000},
                                "bottom": {"type": "integer", "minimum": 0, "maximum": 1000},
                            },
                            "required": ["left", "top", "right", "bottom"],
                            "additionalProperties": false,
                        },
                    },
                    "required": ["status"],
                    "additionalProperties": false,
                }),
                json!({"temperature": 0, "num_predict": 192}),
            )
            .await?;
        if let LocateAnswer::Located { target, .. } = &answer
            && (target.trim().is_empty() || target.chars().count() > MAX_ANSWER_CHARS)
        {
            return Ok(LocateAnswer::Unknown {});
        }
        Ok(answer)
    }

    async fn chat_with_options<T: serde::de::DeserializeOwned>(
        &self,
        messages: Vec<serde_json::Value>,
        schema: schemars::Schema,
        options: serde_json::Value,
    ) -> Result<T, String> {
        let body = Value::from_iter([
            ("think", Value::Bool(false)),
            ("format", schema.into()),
            ("options", options),
            ("messages", Value::Array(messages)),
        ]);
        let body = self.read_chat_response(body).await?;
        let reply: ChatResponse = serde_json::from_slice(&body)
            .map_err(|_| "The response could not be read. Use screenshot.")?;
        if reply.done_reason.as_deref() == Some("length") {
            return Err("The response was incomplete. Use screenshot.".into());
        }
        if reply.message.content.trim().is_empty() {
            return Err("The response was empty. Use screenshot.".into());
        }
        serde_json::from_str(&reply.message.content).map_err(|_| {
            "The response could not be interpreted. Try a more specific request.".into()
        })
    }

    async fn read_chat_response(&self, body: serde_json::Value) -> Result<Vec<u8>, String> {
        #[cfg(all(test, target_os = "linux", feature = "desktop"))]
        crate::observation::MODEL_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        #[cfg(all(target_os = "linux", feature = "desktop"))]
        if let Some(peer) = self.linux_peer {
            return tokio::time::timeout(
                self.timeout,
                private_chat(self.port, peer, self.chat_body(body)),
            )
            .await
            .map_err(|_| "Local descriptions timed out. Use screenshot.")?;
        }
        #[cfg(all(target_os = "macos", feature = "macos"))]
        if let Some((pid, instance)) = self.macos_process {
            return tokio::time::timeout(self.timeout, async {
                let socket = connect_model(self.port).await?;
                let client_port = socket.local_addr().map_err(|_| MODEL_RECIPIENT)?.port();
                if !crate::macos::verify_model_connection(pid, instance, self.port, client_port)
                    .await
                {
                    return Err(MODEL_RECIPIENT.into());
                }
                connected_chat(socket, self.port, self.chat_body(body)).await
            })
            .await
            .map_err(|_| "Local descriptions timed out. Use screenshot.")?;
        }
        self.http_chat(body).await
    }

    async fn http_chat(&self, body: serde_json::Value) -> Result<Vec<u8>, String> {
        let mut response = self
            .chat_request(body)
            .send()
            .await
            .map_err(request_error)?;
        check_chat_status(response.status())?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(request_error)? {
            append_response(&mut body, &chunk)?;
        }
        Ok(body)
    }

    fn chat_request(&self, body: serde_json::Value) -> reqwest::RequestBuilder {
        self.client
            .post(format!("http://127.0.0.1:{}/api/chat", self.port))
            .json(&self.chat_body(body))
    }

    fn chat_body(&self, mut body: serde_json::Value) -> serde_json::Value {
        body["model"] = json!(self.model);
        body["stream"] = json!(false);
        if let Some(keep_alive) = self.keep_alive {
            body["keep_alive"] = json!(keep_alive);
        }
        body
    }
}

fn check_chat_status(status: StatusCode) -> Result<(), String> {
    if status == StatusCode::NOT_FOUND {
        return Err("Local descriptions are unavailable. Use screenshot.".into());
    }
    if !status.is_success() {
        return Err("The request could not be completed. Use screenshot.".into());
    }
    Ok(())
}

fn append_response(response: &mut Vec<u8>, chunk: &[u8]) -> Result<(), String> {
    if chunk.len() > MAX_RESPONSE_BYTES - response.len() {
        return Err("The response exceeded the size limit. Use screenshot.".into());
    }
    response.extend_from_slice(chunk);
    Ok(())
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
async fn private_chat(
    port: u16,
    peer: LinuxModelPeer,
    body: serde_json::Value,
) -> Result<Vec<u8>, String> {
    let socket = connect_model(port).await?;
    let client_port = socket.local_addr().map_err(|_| MODEL_RECIPIENT)?.port();
    // A just-completed connect may still be in the server's accept queue. Wait
    // for ownership of that actual connection to become observable, then fail closed.
    tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            if peer
                .owns_socket(port, Some(client_port))
                .await
                .map_err(|_| MODEL_RECIPIENT)?
            {
                return Ok::<_, &str>(());
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .map_err(|_| MODEL_RECIPIENT)??;
    connected_chat(socket, port, body).await
}

#[cfg(any(
    all(target_os = "linux", feature = "desktop"),
    all(target_os = "macos", feature = "macos"),
))]
const MODEL_RECIPIENT: &str =
    "Could not verify the local model recipient. Restart model setup or use screenshot.";

#[cfg(any(
    all(target_os = "linux", feature = "desktop"),
    all(target_os = "macos", feature = "macos"),
))]
async fn connect_model(port: u16) -> Result<tokio::net::TcpStream, String> {
    tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|_| MODEL_RECIPIENT.into())
}

#[cfg(any(
    all(target_os = "linux", feature = "desktop"),
    all(target_os = "macos", feature = "macos"),
))]
async fn connected_chat(
    socket: tokio::net::TcpStream,
    port: u16,
    body: serde_json::Value,
) -> Result<Vec<u8>, String> {
    use http_body_util::{BodyExt, Full};
    use hyper::{Request, body::Bytes, client::conn::http1};
    use hyper_util::rt::TokioIo;

    // Send pixels only after checking the peer on this exact connection.
    // If the listener exits now the connected socket cannot be redirected.
    let request = Request::post("/api/chat")
        .header("host", format!("127.0.0.1:{port}"))
        .header("content-type", "application/json")
        .header("connection", "close")
        .body(Full::new(Bytes::from(
            serde_json::to_vec(&body).map_err(|_| MODEL_RECIPIENT)?,
        )))
        .map_err(|_| MODEL_RECIPIENT)?;
    let unavailable = "The local model connection ended. Use screenshot.";
    let (mut sender, connection) = http1::handshake(TokioIo::new(socket))
        .await
        .map_err(|_| unavailable)?;
    let transfer = async {
        let mut response = sender
            .send_request(request)
            .await
            .map_err(|_| unavailable)?;
        check_chat_status(response.status())?;
        let mut body = Vec::new();
        while let Some(frame) = response.body_mut().frame().await {
            let frame = frame.map_err(|_| unavailable)?;
            if let Some(data) = frame.data_ref() {
                append_response(&mut body, data)?;
            }
        }
        Ok(body)
    };
    tokio::pin!(transfer);
    tokio::select! {
        biased;
        result = &mut transfer => result,
        closed = connection => {
            closed.map_err(|_| unavailable)?;
            transfer.await
        }
    }
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
#[derive(Clone, Copy)]
pub(crate) struct LinuxModelPeer {
    pid: u32,
    start: u64,
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
impl LinuxModelPeer {
    pub(crate) async fn new(pid: u32) -> io::Result<Self> {
        let start = tokio::task::spawn_blocking(move || Self::start_time(pid))
            .await
            .map_err(io::Error::other)??;
        Ok(Self { pid, start })
    }

    fn start_time(pid: u32) -> io::Result<u64> {
        let name_end = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
        // comm is wrapped in parentheses and may itself contain parentheses.
        name_end
            .rsplit_once(") ")
            .and_then(|(_, fields)| fields.split_ascii_whitespace().nth(19))
            .and_then(|field| field.parse().ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid model process start time",
                )
            })
    }

    pub(crate) async fn owns_socket(self, port: u16, client_port: Option<u16>) -> io::Result<bool> {
        tokio::task::spawn_blocking(move || {
            if Self::start_time(self.pid)? != self.start {
                return Ok(false);
            }
            let table = std::fs::read_to_string("/proc/net/tcp")?;
            let Some(inode) = socket_inode(&table, port, client_port) else {
                return Ok(false);
            };
            let wanted = format!("socket:[{inode}]");
            let descriptors = std::fs::read_dir(format!("/proc/{}/fd", self.pid))?;
            for entry in descriptors {
                let entry = entry?;
                if std::fs::read_link(entry.path())
                    .is_ok_and(|path| path.as_os_str() == std::ffi::OsStr::new(&wanted))
                {
                    return Ok(Self::start_time(self.pid)? == self.start);
                }
            }
            Ok(false)
        })
        .await
        .map_err(io::Error::other)?
    }
}

#[cfg(all(target_os = "linux", feature = "desktop"))]
fn socket_inode(table: &str, port: u16, client_port: Option<u16>) -> Option<u64> {
    // SAFETY: geteuid reads the caller's UID without mutating program state.
    let uid = unsafe { libc::geteuid() };
    let loopback = u32::from_ne_bytes([127, 0, 0, 1]);
    let local = format!("{loopback:08X}:{port:04X}");
    let (remote, state) = match client_port {
        Some(port) => (format!("{loopback:08X}:{port:04X}"), "01"),
        None => ("00000000:0000".into(), "0A"),
    };
    table.lines().skip(1).find_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        let _ = fields.next()?;
        if fields.next()? != local || fields.next()? != remote || fields.next()? != state {
            return None;
        }
        if fields.nth(3)?.parse::<u32>().ok()? != uid {
            return None;
        }
        fields
            .nth(1)?
            .parse::<u64>()
            .ok()
            .filter(|inode| *inode != 0)
    })
}

fn default_chat_options() -> serde_json::Value {
    json!({"temperature":0,"num_predict":768})
}

pub(crate) fn valid_model_name(name: &str) -> bool {
    name.len() <= 256
        && name.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && !part.starts_with(':')
                && !part.ends_with(':')
                && part.bytes().filter(|&byte| byte == b':').count() <= 1
                && part.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':')
                })
        })
}

fn request_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        "The request timed out. Use screenshot.".into()
    } else if error.is_connect() {
        "Local descriptions are unavailable. Use screenshot.".into()
    } else {
        "The request could not be completed. Use screenshot.".into()
    }
}

fn positive_env<T>(name: &str, default: T) -> io::Result<T>
where
    T: std::str::FromStr + PartialEq + Default,
{
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} must be a positive integer."),
        )
    };
    match env::var(name) {
        Ok(value) => value
            .parse::<T>()
            .ok()
            .filter(|value| *value != T::default())
            .ok_or_else(invalid),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(env::VarError::NotUnicode(_)) => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use axum::{Json, Router, routing::post};
    use serde_json::Value;
    use tokio::net::TcpListener;

    use super::*;

    #[cfg(all(target_os = "linux", feature = "desktop"))]
    #[tokio::test]
    async fn unapproved_listener_receives_no_model_request_bytes() {
        use tokio::{io::AsyncReadExt, net::TcpListener, time::timeout};
        let unapproved = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = unapproved.local_addr().unwrap().port();
        let mut unrelated = tokio::process::Command::new("sleep")
            .arg("5")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let wrong_peer = LinuxModelPeer::new(unrelated.id().unwrap()).await.unwrap();
        let request = private_chat(
            port,
            wrong_peer,
            json!({"messages":[{"images":["synthetic"]}]}),
        );
        let peer = async {
            let (mut peer, _) = unapproved.accept().await.unwrap();
            let mut bytes = Vec::new();
            peer.read_to_end(&mut bytes).await.unwrap();
            bytes
        };
        let (result, received) = timeout(Duration::from_secs(2), async {
            tokio::join!(request, peer)
        })
        .await
        .unwrap();
        assert!(
            result
                .unwrap_err()
                .contains("verify the local model recipient")
        );
        assert!(received.is_empty());
        unrelated.kill().await.unwrap();
    }

    #[tokio::test]
    async fn focused_questions_send_a_bounded_request_and_validate_answers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = Router::new().route(
            "/api/chat",
            post(|Json(request): Json<Value>| async move {
                assert_eq!(request["stream"], false);
                assert_eq!(request["think"], false);
                assert_eq!(
                    request["options"],
                    json!({"temperature": 0, "num_predict": 128})
                );
                assert_eq!(
                    request["format"]["properties"]["status"]["enum"],
                    json!(["answered", "unknown", "ambiguous"])
                );
                assert!(request["format"].get("oneOf").is_none());
                let messages = request["messages"].as_array().unwrap();
                assert_eq!(messages.len(), 2);
                assert_eq!(
                    messages[0],
                    json!({"role": "system", "content": QUESTION_PROMPT.trim_end()})
                );
                assert_eq!(messages[1]["role"], "user");
                assert_eq!(messages[1]["images"], json!(["aW1hZ2U="]));
                let reply = match messages[1]["content"].as_str().unwrap() {
                    "Which filename is visible?" => {
                        json!({"status": "answered", "answer": "é.png"})
                    }
                    "Which button is currently pressed?" => json!({"status": "unknown"}),
                    "Which dialog has an Export button?" => json!({"status": "ambiguous"}),
                    "Whitespace" => json!({"status": "answered", "answer": "  "}),
                    "Too long" => {
                        json!({"status": "answered", "answer": "é".repeat(MAX_ANSWER_CHARS + 1)})
                    }
                    "Unexpected key" => json!({"status": "unknown", "answer": "Extra content"}),
                    _ => panic!("unexpected question"),
                };
                Json(json!({"message": {"content": reply.to_string()}, "done_reason": "stop"}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let model = Ollama::new(port, Duration::from_secs(5)).unwrap();

        assert!(matches!(
            model.answer("Which filename is visible?", b"image").await.unwrap(),
            FocusedAnswer::Answered { answer } if answer == "é.png"
        ));
        assert!(matches!(
            model
                .answer("Which button is currently pressed?", b"image")
                .await
                .unwrap(),
            FocusedAnswer::Unknown {}
        ));
        assert!(matches!(
            model
                .answer("Which dialog has an Export button?", b"image")
                .await
                .unwrap(),
            FocusedAnswer::Ambiguous {}
        ));
        for bad_response in ["Whitespace", "Too long", "Unexpected key"] {
            assert!(
                model.answer(bad_response, b"image").await.is_err(),
                "{bad_response}"
            );
        }
        server.abort();
    }
}
