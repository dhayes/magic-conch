use std::{
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

tokio::task_local! { static REQUEST_ID: u64; }

fn timestamp_us() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
}

pub(crate) async fn request<T>(stage: &'static str, work: impl Future<Output = T>) -> T {
    match Span::begin(stage) {
        Some(span) => REQUEST_ID.scope(span.id, work).await,
        None => work.await,
    }
}

pub(crate) struct Span {
    stage: &'static str,
    id: u64,
    started: Instant,
    request: u64,
}

impl Span {
    pub(crate) fn begin(stage: &'static str) -> Option<Self> {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);

        if !*ENABLED.get_or_init(|| std::env::var("LINUX_DESKTOP_MCP_TRACE").as_deref() == Ok("1"))
        {
            return None;
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let request = REQUEST_ID.try_with(|id| *id).unwrap_or(id);
        let started = Instant::now();
        eprintln!(
            "desktop-mcp trace {id} begin {stage} request={request} unix_us={}",
            timestamp_us()
        );
        Some(Self {
            stage,
            id,
            started,
            request,
        })
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let Self {
            stage,
            id,
            started,
            request,
        } = self;
        let elapsed = started.elapsed();
        eprintln!(
            "desktop-mcp trace {id} end {stage} elapsed_ms={} request={request} unix_us={} elapsed_us={}",
            elapsed.as_millis(),
            timestamp_us(),
            elapsed.as_micros(),
        );
    }
}
