//! Event-driven CDP process pool and HTTP/WebSocket gateway.
//!
//! Each profile key owns a separate process. Concurrent requests for the same
//! key share its first launch configuration; unrelated keys launch in parallel.
//! No periodic sweep runs: optional idle expiry is a cancelled/rearmed deadline.
//! Raw CDP clients own their target setup. The server rejects context defaults
//! that would otherwise require Page::initialize on externally created targets.

use crate::{
    config::{FingerprintSeed, ProxyConfig},
    runtime::{self, EngineKind, LaunchRequest, ManagedBrowser, ShutdownReceipt},
};
use axum::{
    Json, Router,
    extract::{
        Path, Query, State, WebSocketUpgrade,
        ws::{Message as ClientMessage, WebSocket},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt, stream::FuturesUnordered};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    future::IntoFuture,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{Mutex as AsyncMutex, watch},
    task::JoinHandle,
};
use tokio_tungstenite::tungstenite::Message as EngineMessage;

const DEFAULT_KEY: &str = "__default__";

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("invalid CDP server configuration: {0}")]
    Configuration(String),
    #[error("CDP server I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("CDP server worker failed: {0}")]
    Worker(String),
    #[error("CDP server shutdown left unverified process cleanup: {report:?}")]
    CleanupIncomplete { report: ServerReport },
}

#[derive(Clone)]
pub struct ServeOptions {
    pub launch: LaunchRequest,
    pub bind: SocketAddr,
    pub bearer_token: Option<String>,
    pub max_sessions: usize,
    pub idle_timeout: Option<Duration>,
    /// Keep per-key profiles under runtime_root/profiles after a process exits.
    pub keep_profiles: bool,
    /// Explicit public base URL for a trusted TLS reverse proxy. Forwarded
    /// headers are never trusted implicitly.
    pub public_base_url: Option<String>,
    pub max_message_bytes: usize,
}

impl std::fmt::Debug for ServeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeOptions")
            .field("bind", &self.bind)
            .field("authenticated", &self.bearer_token.is_some())
            .field("max_sessions", &self.max_sessions)
            .field("idle_timeout", &self.idle_timeout)
            .field("keep_profiles", &self.keep_profiles)
            .finish_non_exhaustive()
    }
}

impl ServeOptions {
    pub fn new(launch: LaunchRequest) -> Self {
        Self {
            launch,
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            bearer_token: None,
            max_sessions: 8,
            idle_timeout: None,
            keep_profiles: false,
            public_base_url: None,
            max_message_bytes: 64 * 1024 * 1024,
        }
    }

    pub fn validate(&self) -> Result<(), ServerError> {
        validate_target_defaults(&self.launch).map_err(ServerError::Configuration)?;
        if !self.bind.ip().is_loopback() && self.bearer_token.is_none() {
            return Err(ServerError::Configuration(
                "a non-loopback listener requires a bearer token".into(),
            ));
        }
        if self
            .bearer_token
            .as_ref()
            .is_some_and(|token| token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()))
        {
            return Err(ServerError::Configuration(
                "bearer token must be nonempty without whitespace/control characters".into(),
            ));
        }
        if self.max_sessions == 0
            || self.max_message_bytes == 0
            || self.idle_timeout.is_some_and(|duration| duration.is_zero())
        {
            return Err(ServerError::Configuration(
                "session/message budgets and enabled idle timeout must be positive".into(),
            ));
        }
        if self.launch.profile.is_some() {
            return Err(ServerError::Configuration(
                "a pool cannot share one explicit profile; use keep_profiles".into(),
            ));
        }
        if let Some(base) = &self.public_base_url {
            let url = url::Url::parse(base)
                .map_err(|_| ServerError::Configuration("invalid public base URL".into()))?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
                || url.path() != "/"
            {
                return Err(ServerError::Configuration(
                    "public base URL must be an HTTP(S) origin".into(),
                ));
            }
        }
        Ok(())
    }
}

fn validate_target_defaults(request: &LaunchRequest) -> Result<(), String> {
    request
        .options
        .context
        .validate()
        .map_err(|error| format!("invalid server context options: {error}"))?;
    let requested = serde_json::to_value(&request.options.context)
        .map_err(|_| "cannot validate server context options".to_owned())?;
    let defaults = serde_json::to_value(crate::config::ContextOptions::default())
        .map_err(|_| "cannot validate server context defaults".to_owned())?;
    let mut unsupported = Vec::new();
    for (name, value) in requested
        .as_object()
        .expect("context options serialize to an object")
    {
        // No emulated viewport is already the native process default.
        if name != "no_viewport" && defaults.get(name) != Some(value) {
            unsupported.push(format!("context.{name}"));
        }
    }
    if request.engine == EngineKind::Chromium {
        if request.options.timezone.is_some() {
            unsupported.push("timezone".into());
        }
        if request.options.timezone_id.is_some() {
            unsupported.push("timezone_id".into());
        }
        if request.options.locale.is_some() {
            unsupported.push("locale".into());
        }
        if request.options.geoip {
            unsupported.push("geoip".into());
        }
        for argument in &request.options.args {
            let flag = argument.split('=').next().unwrap_or(argument);
            if matches!(
                flag,
                "--fingerprint-timezone" | "--fingerprint-locale" | "--lang"
            ) {
                unsupported.push(flag.to_owned());
            }
        }
    }
    if !unsupported.is_empty() {
        unsupported.sort();
        unsupported.dedup();
        return Err(format!(
            "server cannot apply these defaults to raw CDP targets: {}; configure them through the Rust Browser/Context API or the connecting client. Chromium timezone/locale defaults need a target-attachment bridge; Cloak process flags remain engine-side",
            unsupported.join(", ")
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ServerReport {
    pub launched: u64,
    /// Successful launches whose process exit and resource cleanup were verified.
    pub closed: u64,
    pub launch_failures: u64,
    pub forced_terminations: u64,
    pub unsuccessful_exits: u64,
    pub cleanup_failures: u64,
    /// Unverified cleanup retains its process reservation until server shutdown.
    pub retained_sessions: u64,
    /// Bounded evidence for the most recent verified process shutdown. No paths,
    /// credentials, endpoints or profile identifiers are included.
    pub last_shutdown: Option<ShutdownReceipt>,
}

pub struct ServerHandle {
    address: SocketAddr,
    shutdown: watch::Sender<bool>,
    worker: Option<JoinHandle<Result<ServerReport, ServerError>>>,
}

impl ServerHandle {
    pub async fn start(options: ServeOptions) -> Result<Self, ServerError> {
        options.validate()?;
        crate::init_tls();
        let listener = TcpListener::bind(options.bind).await?;
        let address = listener.local_addr()?;
        let (shutdown, mut stop) = watch::channel(false);
        let pool = Arc::new(Pool {
            options,
            address,
            entries: AsyncMutex::new(HashMap::new()),
            shutdown: shutdown.clone(),
            shutting_down: AtomicBool::new(false),
            launched: AtomicU64::new(0),
            closed: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            forced_terminations: AtomicU64::new(0),
            unsuccessful_exits: AtomicU64::new(0),
            cleanup_failures: AtomicU64::new(0),
            retained_sessions: AtomicU64::new(0),
            last_shutdown: Mutex::new(None),
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(15))
                .build()
                .map_err(|error| ServerError::Configuration(error.to_string()))?,
        });
        let router = Router::new()
            .route("/", get(status))
            .route("/profiles", get(status))
            .route("/json/version", get(version))
            .route("/json/version/", get(version))
            .route("/json/list", get(targets))
            .route("/json/list/", get(targets))
            .route("/json", get(targets))
            .route("/json/", get(targets))
            .route("/profiles/{seed}/close", post(close_profile))
            .route("/fingerprint/{seed}/close", post(close_profile))
            .route(
                "/fingerprint/{seed}/devtools/{*path}",
                get(websocket_profile),
            )
            .route("/devtools/{*path}", get(websocket_default))
            .with_state(pool.clone());
        let mut serve_stop = shutdown.subscribe();
        let worker = tokio::spawn(async move {
            let server = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    if !*serve_stop.borrow() {
                        let _ = serve_stop.changed().await;
                    }
                })
                .into_future();
            tokio::pin!(server);
            let result = tokio::select! {
                result = &mut server => result,
                _ = stop.changed() => {
                    pool.shutdown_all().await;
                    server.await
                }
            };
            pool.shutdown_all().await;
            result?;
            let report = pool.report();
            if report.retained_sessions != 0 {
                Err(ServerError::CleanupIncomplete { report })
            } else {
                Ok(report)
            }
        });
        Ok(Self {
            address,
            shutdown,
            worker: Some(worker),
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub async fn shutdown(mut self) -> Result<ServerReport, ServerError> {
        self.shutdown.send_replace(true);
        self.worker
            .take()
            .expect("server worker present")
            .await
            .map_err(|error| ServerError::Worker(error.to_string()))?
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.shutdown.send_replace(true);
    }
}

#[derive(Clone, Default, Deserialize)]
struct ConnectionQuery {
    #[serde(default, alias = "fingerprint")]
    seed: Option<String>,
    timezone: Option<String>,
    locale: Option<String>,
    proxy: Option<String>,
    geoip: Option<String>,
    #[serde(flatten)]
    fingerprint_options: HashMap<String, String>,
}

impl ConnectionQuery {
    fn key(&self) -> Result<String, ApiError> {
        match &self.seed {
            Some(seed) => {
                validate_seed(seed)?;
                Ok(seed.clone())
            }
            None => Ok(DEFAULT_KEY.into()),
        }
    }

    fn request(&self, pool: &Pool, key: &str) -> Result<LaunchRequest, ApiError> {
        let mut request = pool.options.launch.clone();
        if pool.options.keep_profiles {
            request.profile = Some(request.runtime_root.join("profiles").join(key));
        }
        if let Some(timezone) = &self.timezone {
            request.options.timezone = Some(timezone.clone());
        }
        if let Some(locale) = &self.locale {
            request.options.locale = Some(locale.clone());
        }
        if let Some(proxy) = &self.proxy {
            request.options.proxy = Some(
                ProxyConfig::parse(proxy)
                    .map_err(|_| ApiError::bad("invalid proxy configuration"))?,
            );
        }
        if let Some(geoip) = &self.geoip {
            request.options.geoip = match geoip.as_str() {
                "true" | "1" | "yes" => true,
                "false" | "0" | "no" => false,
                _ => return Err(ApiError::bad("geoip must be true/false, 1/0, or yes/no")),
            };
        }
        // A named profile key is not a fingerprint seed. Numeric keys select an
        // explicit engine seed only when the selected backend implements it.
        if request.engine == EngineKind::CloakChromium
            && key != DEFAULT_KEY
            && let Ok(number) = key.parse::<u32>()
        {
            request.options.fingerprint_seed = Some(
                FingerprintSeed::new(number)
                    .map_err(|_| ApiError::bad("fingerprint seed must be positive"))?,
            );
        }
        for (name, value) in &self.fingerprint_options {
            if name.is_empty()
                || name.len() > 128
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                || value.contains('\0')
            {
                return Err(ApiError::bad("invalid fingerprint option"));
            }
            request
                .options
                .args
                .push(format!("--fingerprint-{name}={value}"));
        }
        request
            .options
            .context
            .validate()
            .map_err(|_| ApiError::bad("invalid browser context options"))?;
        validate_target_defaults(&request).map_err(|message| ApiError {
            status: StatusCode::BAD_REQUEST,
            message,
        })?;
        Ok(request)
    }
}

fn validate_seed(seed: &str) -> Result<(), ApiError> {
    if seed.is_empty()
        || seed.len() > 128
        || seed == DEFAULT_KEY
        || !seed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        Err(ApiError::bad(
            "profile key must contain 1..128 ASCII letters, digits, underscores, or hyphens",
        ))
    } else {
        Ok(())
    }
}

#[derive(Clone)]
enum EntryState {
    Starting,
    Ready(Arc<Session>),
    Failed(ApiError),
    /// Fail closed: do not admit another process while this process's cleanup
    /// lacks a receipt. Its runtime actor keeps ownership if still running.
    CleanupFailed(ApiError),
    Closed(ShutdownReceipt),
}

#[derive(Default)]
struct CloseOutcome {
    terminated: bool,
    receipt: Option<ShutdownReceipt>,
}

struct Entry {
    state: watch::Sender<EntryState>,
}

struct Session {
    managed: AsyncMutex<Option<ManagedBrowser>>,
    transport: crate::cdp::CdpClient,
    endpoint: String,
    process_id: u32,
    fingerprint_seed: Option<u32>,
    lifecycle: Mutex<Lifecycle>,
    shutdown: watch::Sender<bool>,
}

#[derive(Default)]
struct Lifecycle {
    connections: usize,
    generation: u64,
    closing: bool,
    idle_task: Option<tokio::task::AbortHandle>,
}

struct Pool {
    options: ServeOptions,
    address: SocketAddr,
    entries: AsyncMutex<HashMap<String, Arc<Entry>>>,
    shutdown: watch::Sender<bool>,
    shutting_down: AtomicBool,
    launched: AtomicU64,
    closed: AtomicU64,
    failures: AtomicU64,
    forced_terminations: AtomicU64,
    unsuccessful_exits: AtomicU64,
    cleanup_failures: AtomicU64,
    retained_sessions: AtomicU64,
    last_shutdown: Mutex<Option<ShutdownReceipt>>,
    http: reqwest::Client,
}

impl Pool {
    fn report(&self) -> ServerReport {
        ServerReport {
            launched: self.launched.load(Ordering::Relaxed),
            closed: self.closed.load(Ordering::Relaxed),
            launch_failures: self.failures.load(Ordering::Relaxed),
            forced_terminations: self.forced_terminations.load(Ordering::Relaxed),
            unsuccessful_exits: self.unsuccessful_exits.load(Ordering::Relaxed),
            cleanup_failures: self.cleanup_failures.load(Ordering::Relaxed),
            retained_sessions: self.retained_sessions.load(Ordering::Relaxed),
            last_shutdown: self
                .last_shutdown
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone(),
        }
    }

    async fn get(
        self: &Arc<Self>,
        query: &ConnectionQuery,
    ) -> Result<(String, Arc<Entry>, Arc<Session>), ApiError> {
        let key = query.key()?;
        // Validate even a reused key: unsupported defaults must never appear to
        // have been applied merely because a browser was already running.
        let request = query.request(self, &key)?;
        loop {
            if self.shutting_down.load(Ordering::Acquire) || *self.shutdown.borrow() {
                return Err(ApiError::unavailable("server is shutting down"));
            }
            let entry = {
                let mut entries = self.entries.lock().await;
                if self.shutting_down.load(Ordering::Acquire) || *self.shutdown.borrow() {
                    return Err(ApiError::unavailable("server is shutting down"));
                }
                if let Some(entry) = entries.get(&key) {
                    entry.clone()
                } else {
                    if entries.len() >= self.options.max_sessions {
                        return Err(ApiError {
                            status: StatusCode::TOO_MANY_REQUESTS,
                            message: "browser process budget is full".into(),
                        });
                    }
                    let (state, _) = watch::channel(EntryState::Starting);
                    let entry = Arc::new(Entry { state });
                    entries.insert(key.clone(), entry.clone());
                    self.spawn_launch(key.clone(), entry.clone(), request.clone());
                    entry
                }
            };
            let mut receiver = entry.state.subscribe();
            loop {
                let state = receiver.borrow_and_update().clone();
                match state {
                    EntryState::Starting => {
                        receiver
                            .changed()
                            .await
                            .map_err(|_| ApiError::unavailable("browser launch interrupted"))?;
                    }
                    EntryState::Ready(session) => {
                        if session.transport.is_closed() {
                            let owner = {
                                let mut lifecycle =
                                    session.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                                if lifecycle.closing {
                                    false
                                } else {
                                    lifecycle.closing = true;
                                    if let Some(task) = lifecycle.idle_task.take() {
                                        task.abort();
                                    }
                                    true
                                }
                            };
                            if owner {
                                self.spawn_close(key.clone(), entry.clone(), session.clone());
                            }
                            receiver.changed().await.map_err(|_| {
                                ApiError::unavailable("browser exit cleanup interrupted")
                            })?;
                            continue;
                        }
                        if session
                            .lifecycle
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .closing
                        {
                            receiver
                                .changed()
                                .await
                                .map_err(|_| ApiError::unavailable("browser is closing"))?;
                            continue;
                        }
                        self.arm_idle(&key, &entry, &session);
                        return Ok((key, entry, session));
                    }
                    EntryState::Failed(error) => {
                        self.remove_if(&key, &entry).await;
                        return Err(error);
                    }
                    EntryState::CleanupFailed(error) => return Err(error),
                    EntryState::Closed(_) => {
                        self.remove_if(&key, &entry).await;
                        break;
                    }
                }
            }
        }
    }

    fn spawn_launch(self: &Arc<Self>, key: String, entry: Arc<Entry>, mut request: LaunchRequest) {
        let pool = self.clone();
        // The launch actor owns a child as soon as Spawned is emitted. Signal
        // cancellation cooperatively and await its cleanup receipt; dropping a
        // launch future cannot prove that its process or profile is gone.
        request.cancellation = Some(self.shutdown.subscribe());
        tokio::spawn(async move {
            match runtime::launch(request).await {
                Ok(managed) => {
                    let receipt = managed.receipt().clone();
                    let transport = managed.browser().client().clone();
                    let (stop, _) = watch::channel(false);
                    let session = Arc::new(Session {
                        transport: transport.clone(),
                        endpoint: receipt.endpoint,
                        process_id: receipt.process_id,
                        fingerprint_seed: receipt.fingerprint_seed,
                        managed: AsyncMutex::new(Some(managed)),
                        lifecycle: Mutex::new(Lifecycle::default()),
                        shutdown: stop,
                    });
                    pool.launched.fetch_add(1, Ordering::Relaxed);
                    entry.state.send_replace(EntryState::Ready(session.clone()));
                    pool.arm_idle(&key, &entry, &session);
                    let weak_pool = Arc::downgrade(&pool);
                    let weak_entry = Arc::downgrade(&entry);
                    let weak_session = Arc::downgrade(&session);
                    tokio::spawn(async move {
                        transport.wait_closed().await;
                        if let (Some(pool), Some(entry), Some(session)) = (
                            weak_pool.upgrade(),
                            weak_entry.upgrade(),
                            weak_session.upgrade(),
                        ) {
                            let owner = {
                                let mut lifecycle =
                                    session.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                                if lifecycle.closing {
                                    false
                                } else {
                                    lifecycle.closing = true;
                                    if let Some(task) = lifecycle.idle_task.take() {
                                        task.abort();
                                    }
                                    true
                                }
                            };
                            if owner {
                                pool.spawn_close(key, entry, session);
                            }
                        }
                    });
                }
                Err(error) => {
                    pool.failures.fetch_add(1, Ordering::Relaxed);
                    if error.cleanup_unverified() {
                        pool.retain_cleanup_failure(&entry);
                    } else {
                        let failure = if *pool.shutdown.borrow() {
                            ApiError::unavailable("server is shutting down")
                        } else {
                            ApiError {
                                status: StatusCode::BAD_GATEWAY,
                                message: "browser launch failed; verify executable, engine capabilities, profile permissions, and host support".into(),
                            }
                        };
                        entry.state.send_replace(EntryState::Failed(failure));
                        pool.remove_if(&key, &entry).await;
                    }
                }
            }
        });
    }

    async fn remove_if(&self, key: &str, expected: &Arc<Entry>) {
        let mut entries = self.entries.lock().await;
        if entries
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, expected))
        {
            entries.remove(key);
        }
    }

    fn arm_idle(self: &Arc<Self>, key: &str, entry: &Arc<Entry>, session: &Arc<Session>) {
        let Some(timeout) = self.options.idle_timeout else {
            return;
        };
        let mut lifecycle = session.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        if lifecycle.connections != 0 || lifecycle.closing {
            return;
        }
        if let Some(task) = lifecycle.idle_task.take() {
            task.abort();
        }
        lifecycle.generation = lifecycle.generation.wrapping_add(1);
        let generation = lifecycle.generation;
        let weak_pool = Arc::downgrade(self);
        let weak_entry = Arc::downgrade(entry);
        let weak_session = Arc::downgrade(session);
        let key = key.to_owned();
        let task = tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            if let (Some(pool), Some(entry), Some(session)) = (
                weak_pool.upgrade(),
                weak_entry.upgrade(),
                weak_session.upgrade(),
            ) {
                let should_close = {
                    let mut lifecycle = session.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                    if lifecycle.generation != generation
                        || lifecycle.connections != 0
                        || lifecycle.closing
                    {
                        false
                    } else {
                        lifecycle.closing = true;
                        lifecycle.idle_task.take();
                        true
                    }
                };
                if should_close {
                    pool.spawn_close(key, entry, session);
                }
            }
        });
        lifecycle.idle_task = Some(task.abort_handle());
    }

    fn connection(
        self: &Arc<Self>,
        key: String,
        entry: Arc<Entry>,
        session: Arc<Session>,
    ) -> Result<ConnectionLease, ApiError> {
        {
            let mut lifecycle = session.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            if lifecycle.closing {
                return Err(ApiError::unavailable("browser is closing"));
            }
            lifecycle.connections = lifecycle
                .connections
                .checked_add(1)
                .ok_or_else(|| ApiError::unavailable("connection count exhausted"))?;
            lifecycle.generation = lifecycle.generation.wrapping_add(1);
            if let Some(task) = lifecycle.idle_task.take() {
                task.abort();
            }
        }
        Ok(ConnectionLease {
            pool: Arc::downgrade(self),
            key,
            entry,
            session,
        })
    }

    async fn close_key(self: &Arc<Self>, key: &str) -> Result<CloseOutcome, ApiError> {
        let entry = self.entries.lock().await.get(key).cloned();
        let Some(entry) = entry else {
            return Ok(CloseOutcome::default());
        };
        let mut state = entry.state.subscribe();
        loop {
            let current = state.borrow_and_update().clone();
            match current {
                EntryState::Starting => {
                    state
                        .changed()
                        .await
                        .map_err(|_| ApiError::unavailable("browser launch cleanup interrupted"))?;
                }
                EntryState::Ready(session) => {
                    let owner = {
                        let mut lifecycle =
                            session.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                        if lifecycle.closing {
                            false
                        } else {
                            lifecycle.closing = true;
                            if let Some(task) = lifecycle.idle_task.take() {
                                task.abort();
                            }
                            true
                        }
                    };
                    if owner {
                        self.spawn_close(key.to_owned(), entry.clone(), session);
                    }
                    state.changed().await.map_err(|_| {
                        ApiError::unavailable("browser process cleanup interrupted")
                    })?;
                }
                EntryState::Failed(_) => {
                    self.remove_if(key, &entry).await;
                    return Ok(CloseOutcome::default());
                }
                EntryState::CleanupFailed(error) => return Err(error),
                EntryState::Closed(receipt) => {
                    self.remove_if(key, &entry).await;
                    return Ok(CloseOutcome {
                        terminated: true,
                        receipt: Some(receipt),
                    });
                }
            }
        }
    }

    fn spawn_close(self: &Arc<Self>, key: String, entry: Arc<Entry>, session: Arc<Session>) {
        // Once closure begins it owns a task independent of an HTTP caller.
        // Cancelling a request cannot strand a closing profile in the registry.
        let pool = self.clone();
        tokio::spawn(async move {
            pool.finish_close(&key, &entry, &session).await;
        });
    }

    async fn finish_close(self: &Arc<Self>, key: &str, entry: &Arc<Entry>, session: &Arc<Session>) {
        session.shutdown.send_replace(true);
        let managed = session.managed.lock().await.take();
        let Some(managed) = managed else {
            self.retain_cleanup_failure(entry);
            return;
        };
        let receipt = match managed.close_with_report().await {
            Ok(receipt) if receipt.termination_verified => receipt,
            Ok(_) | Err(_) => {
                self.retain_cleanup_failure(entry);
                return;
            }
        };
        self.closed.fetch_add(1, Ordering::Relaxed);
        if receipt.forced {
            self.forced_terminations.fetch_add(1, Ordering::Relaxed);
        }
        if !receipt.exited_successfully {
            self.unsuccessful_exits.fetch_add(1, Ordering::Relaxed);
        }
        *self
            .last_shutdown
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(receipt.clone());
        entry.state.send_replace(EntryState::Closed(receipt));
        self.remove_if(key, entry).await;
    }

    fn retain_cleanup_failure(&self, entry: &Entry) {
        self.cleanup_failures.fetch_add(1, Ordering::Relaxed);
        self.retained_sessions.fetch_add(1, Ordering::Relaxed);
        entry.state.send_replace(EntryState::CleanupFailed(ApiError::unavailable(
            "browser process or profile cleanup could not be verified; its process reservation remains occupied",
        )));
    }

    async fn shutdown_all(self: &Arc<Self>) {
        if self.shutting_down.swap(true, Ordering::AcqRel) {
            return;
        }
        self.shutdown.send_replace(true);
        let keys: Vec<_> = self.entries.lock().await.keys().cloned().collect();
        let mut closing = FuturesUnordered::new();
        for key in keys {
            closing.push(async move {
                let _ = self.close_key(&key).await;
            });
        }
        while closing.next().await.is_some() {}
    }

    fn public_origin(&self) -> String {
        self.options
            .public_base_url
            .as_ref()
            .map(|base| base.trim_end_matches('/').to_owned())
            .unwrap_or_else(|| format!("http://{}", self.address))
    }

    fn public_ws(&self, key: &str, path: &str) -> String {
        let origin = self.public_origin();
        let origin = if let Some(rest) = origin.strip_prefix("https://") {
            format!("wss://{rest}")
        } else {
            format!("ws://{}", origin.trim_start_matches("http://"))
        };
        if key == DEFAULT_KEY {
            format!("{origin}/devtools/{path}")
        } else {
            format!("{origin}/fingerprint/{key}/devtools/{path}")
        }
    }
}

struct ConnectionLease {
    pool: Weak<Pool>,
    key: String,
    entry: Arc<Entry>,
    session: Arc<Session>,
}
impl Drop for ConnectionLease {
    fn drop(&mut self) {
        {
            let mut lifecycle = self
                .session
                .lifecycle
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            lifecycle.connections = lifecycle.connections.saturating_sub(1);
        }
        if let Some(pool) = self.pool.upgrade() {
            pool.arm_idle(&self.key, &self.entry, &self.session);
        }
    }
}

#[derive(Debug, Clone)]
struct ApiError {
    status: StatusCode,
    message: String,
}
impl ApiError {
    fn bad(message: &str) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }
    fn unavailable(message: &str) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: message.into(),
        }
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({"error": self.message}))).into_response()
    }
}

fn authorize(pool: &Pool, headers: &HeaderMap) -> Result<(), ApiError> {
    if let Some(expected) = &pool.options.bearer_token {
        let supplied = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or("");
        // Compare the complete token without a prefix-dependent early return.
        let mut difference = supplied.len() ^ expected.len();
        for (a, b) in supplied.bytes().zip(expected.bytes()) {
            difference |= usize::from(a ^ b);
        }
        if difference != 0 {
            return Err(ApiError {
                status: StatusCode::UNAUTHORIZED,
                message: "valid bearer authorization required".into(),
            });
        }
    }
    if let Some(origin) = headers.get("origin") {
        let origin = origin
            .to_str()
            .map_err(|_| ApiError::bad("invalid origin header"))?;
        if origin != pool.public_origin() {
            return Err(ApiError {
                status: StatusCode::FORBIDDEN,
                message: "cross-origin control requests are not accepted".into(),
            });
        }
    }
    // Do not let a hostile hostname rebind an unauthenticated loopback service.
    if pool.options.bearer_token.is_none() {
        let expected = pool.address.to_string();
        if headers.get("host").and_then(|value| value.to_str().ok()) != Some(expected.as_str()) {
            return Err(ApiError {
                status: StatusCode::FORBIDDEN,
                message: "host does not match the configured listener".into(),
            });
        }
    }
    Ok(())
}

async fn status(
    State(pool): State<Arc<Pool>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    authorize(&pool, &headers)?;
    let entries: Vec<_> = pool
        .entries
        .lock()
        .await
        .iter()
        .map(|(key, entry)| (key.clone(), entry.clone()))
        .collect();
    let mut profiles = Vec::with_capacity(entries.len());
    for (key, entry) in entries {
        let state = entry.state.borrow().clone();
        profiles.push(match state {
            EntryState::Ready(session) => {
                let lifecycle = session.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                json!({"key": key, "state": if lifecycle.closing { "closing" } else { "running" }, "process_id": session.process_id,
                    "fingerprint_seed": session.fingerprint_seed, "connections": lifecycle.connections, "idle_cleanup_pending": lifecycle.idle_task.is_some()})
            }
            EntryState::Starting => json!({"key": key, "state": "starting"}),
            EntryState::Failed(_) => json!({"key": key, "state": "failed"}),
            EntryState::CleanupFailed(_) => json!({"key": key, "state": "cleanup_unverified"}),
            EntryState::Closed(receipt) => json!({"key": key, "state": "closed", "receipt": receipt}),
        });
    }
    profiles.sort_by(|a, b| a["key"].as_str().cmp(&b["key"].as_str()));
    Ok(Json(
        json!({"status": "ok", "profiles": profiles, "max_sessions": pool.options.max_sessions, "idle_timeout_ms": pool.options.idle_timeout.map(|duration| duration.as_millis()), "report": pool.report()}),
    ))
}

async fn engine_json(pool: &Pool, session: &Session, path: &str) -> Result<Value, ApiError> {
    let mut url = url::Url::parse(&session.endpoint)
        .map_err(|_| ApiError::unavailable("invalid engine endpoint"))?;
    url.set_scheme(if url.scheme() == "wss" {
        "https"
    } else {
        "http"
    })
    .map_err(|_| ApiError::unavailable("invalid engine scheme"))?;
    url.set_path(path);
    url.set_query(None);
    pool.http
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|_| ApiError {
            status: StatusCode::BAD_GATEWAY,
            message: "engine discovery unavailable".into(),
        })?
        .json()
        .await
        .map_err(|_| ApiError {
            status: StatusCode::BAD_GATEWAY,
            message: "engine returned invalid discovery JSON".into(),
        })
}

async fn version(
    State(pool): State<Arc<Pool>>,
    headers: HeaderMap,
    Query(query): Query<ConnectionQuery>,
) -> Result<Json<Value>, ApiError> {
    authorize(&pool, &headers)?;
    let (key, entry, session) = pool.get(&query).await?;
    let _lease = pool.connection(key.clone(), entry, session.clone())?;
    let mut data = engine_json(&pool, &session, "/json/version").await?;
    let path = url::Url::parse(&session.endpoint)
        .map_err(|_| ApiError::unavailable("invalid engine endpoint"))?
        .path()
        .trim_start_matches("/devtools/")
        .to_owned();
    data["webSocketDebuggerUrl"] = json!(pool.public_ws(&key, &path));
    data["noxviolaProfileKey"] = json!(key);
    data["noxviolaFingerprintSeed"] = json!(session.fingerprint_seed);
    Ok(Json(data))
}

async fn targets(
    State(pool): State<Arc<Pool>>,
    headers: HeaderMap,
    Query(query): Query<ConnectionQuery>,
) -> Result<Json<Value>, ApiError> {
    authorize(&pool, &headers)?;
    let (key, entry, session) = pool.get(&query).await?;
    let _lease = pool.connection(key.clone(), entry, session.clone())?;
    let mut data = engine_json(&pool, &session, "/json/list").await?;
    let targets = data
        .as_array_mut()
        .ok_or_else(|| ApiError::unavailable("engine target list is not an array"))?;
    for target in targets {
        if let Some(endpoint) = target.get("webSocketDebuggerUrl").and_then(Value::as_str) {
            let path = url::Url::parse(endpoint)
                .map_err(|_| ApiError::unavailable("invalid target endpoint"))?
                .path()
                .trim_start_matches("/devtools/")
                .to_owned();
            target["webSocketDebuggerUrl"] = json!(pool.public_ws(&key, &path));
        }
        for field in ["devtoolsFrontendUrl", "devtoolsFrontendUrlCompat"] {
            if let (Some(frontend), Some(websocket)) = (
                target.get(field).and_then(Value::as_str),
                target.get("webSocketDebuggerUrl").and_then(Value::as_str),
            ) {
                let mut url = url::Url::parse(frontend)
                    .or_else(|_| {
                        url::Url::parse(&pool.public_origin()).and_then(|base| base.join(frontend))
                    })
                    .map_err(|_| ApiError::unavailable("invalid DevTools frontend URL"))?;
                let retained: Vec<(String, String)> = url
                    .query_pairs()
                    .filter(|(key, _)| key != "ws" && key != "wss")
                    .map(|(key, value)| (key.into_owned(), value.into_owned()))
                    .collect();
                url.set_query(None);
                let mut query = url.query_pairs_mut();
                query.extend_pairs(retained);
                if let Some(address) = websocket.strip_prefix("wss://") {
                    query.append_pair("wss", address);
                } else {
                    query.append_pair("ws", websocket.trim_start_matches("ws://"));
                }
                drop(query);
                target[field] = json!(url.to_string());
            }
        }
    }
    Ok(Json(data))
}

async fn close_profile(
    State(pool): State<Arc<Pool>>,
    headers: HeaderMap,
    Path(seed): Path<String>,
) -> Result<Response, ApiError> {
    authorize(&pool, &headers)?;
    validate_seed(&seed)?;
    Ok(match pool.close_key(&seed).await {
        Ok(closed) => Json(
            json!({"seed": seed, "terminated": closed.terminated, "receipt": closed.receipt, "report": pool.report()}),
        ).into_response(),
        Err(error) => (
            error.status,
            Json(json!({"seed": seed, "terminated": false, "receipt": null, "error": error.message, "report": pool.report()})),
        ).into_response(),
    })
}

async fn websocket_profile(
    State(pool): State<Arc<Pool>>,
    headers: HeaderMap,
    Path((seed, path)): Path<(String, String)>,
    Query(mut query): Query<ConnectionQuery>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    authorize(&pool, &headers)?;
    validate_seed(&seed)?;
    if query.seed.as_ref().is_some_and(|key| key != &seed) {
        return Err(ApiError::bad("path and query select different profiles"));
    }
    query.seed = Some(seed);
    websocket(pool, query, path, upgrade).await
}

async fn websocket_default(
    State(pool): State<Arc<Pool>>,
    headers: HeaderMap,
    Path(path): Path<String>,
    Query(query): Query<ConnectionQuery>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    authorize(&pool, &headers)?;
    websocket(pool, query, path, upgrade).await
}

async fn websocket(
    pool: Arc<Pool>,
    query: ConnectionQuery,
    path: String,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    if !(path.starts_with("browser/") || path.starts_with("page/"))
        || path.contains(['?', '#', '\\'])
        || path.split('/').count() != 2
        || path.ends_with('/')
    {
        return Err(ApiError::bad("invalid DevTools endpoint path"));
    }
    let (key, entry, session) = pool.get(&query).await?;
    let lease = pool.connection(key, entry, session.clone())?;
    let mut endpoint = url::Url::parse(&session.endpoint)
        .map_err(|_| ApiError::unavailable("invalid engine endpoint"))?;
    if path.starts_with("page/") {
        endpoint.set_path(&format!("/devtools/{path}"));
    }
    let stop = session.shutdown.subscribe();
    let budget = pool.options.max_message_bytes;
    Ok(upgrade
        .max_message_size(budget)
        .max_frame_size(budget)
        .on_upgrade(move |socket| proxy_socket(socket, endpoint.to_string(), stop, lease, budget)))
}

async fn proxy_socket(
    client: WebSocket,
    endpoint: String,
    mut stop: watch::Receiver<bool>,
    _lease: ConnectionLease,
    max_message_bytes: usize,
) {
    if *stop.borrow() {
        return;
    }
    let mut config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    config.max_message_size = Some(max_message_bytes);
    config.max_frame_size = Some(max_message_bytes);
    let connection = tokio::select! {
        biased;
        _ = stop.changed() => return,
        connection = tokio::time::timeout(Duration::from_secs(15), tokio_tungstenite::connect_async_with_config(&endpoint, Some(config), false)) => connection,
    };
    let Ok(Ok((engine, _))) = connection else {
        return;
    };
    let (mut client_sink, mut client_stream) = client.split();
    let (mut engine_sink, mut engine_stream) = engine.split();
    let to_engine = async {
        while let Some(Ok(message)) = client_stream.next().await {
            let message = match message {
                ClientMessage::Text(value) => EngineMessage::Text(value.to_string().into()),
                ClientMessage::Binary(value) => EngineMessage::Binary(value),
                ClientMessage::Ping(value) => EngineMessage::Ping(value),
                ClientMessage::Pong(value) => EngineMessage::Pong(value),
                ClientMessage::Close(_) => break,
            };
            if engine_sink.send(message).await.is_err() {
                break;
            }
        }
    };
    let to_client = async {
        while let Some(Ok(message)) = engine_stream.next().await {
            let message = match message {
                EngineMessage::Text(value) => ClientMessage::Text(value.to_string().into()),
                EngineMessage::Binary(value) => ClientMessage::Binary(value),
                EngineMessage::Ping(value) => ClientMessage::Ping(value),
                EngineMessage::Pong(value) => ClientMessage::Pong(value),
                EngineMessage::Close(_) => break,
                EngineMessage::Frame(_) => continue,
            };
            if client_sink.send(message).await.is_err() {
                break;
            }
        }
    };
    tokio::select! { _ = to_engine => {}, _ = to_client => {}, _ = stop.changed() => {} }
}
