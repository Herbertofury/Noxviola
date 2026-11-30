//! Event-driven CDP process pool and HTTP/WebSocket gateway.
//!
//! Each profile key owns a separate process. Concurrent requests for the same
//! key share its first launch configuration; unrelated keys launch in parallel.
//! No periodic sweep runs: optional idle expiry is a cancelled/rearmed deadline.
//! Private CDP sessions apply defaults before remote targets resume; clients
//! retain ownership of their targets and contexts.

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
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    future::IntoFuture,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::Pin,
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
    /// Per-client request ledger while the defaults bridge is active, and the
    /// outstanding Browser.close budget on every relay. Other plain-relay
    /// commands use transport backpressure. Internal resume commands remain
    /// independent of this client request capacity.
    pub max_in_flight_commands: usize,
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
            max_in_flight_commands: 256,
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
            || self.max_in_flight_commands == 0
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
    let mut unsupported: Vec<String> = request
        .options
        .context
        .extra
        .keys()
        .map(|name| format!("context.{name}"))
        .collect();
    if request.options.context.base_url.is_some() {
        unsupported.push("context.base_url".into());
    }
    if !unsupported.is_empty() {
        unsupported.sort();
        return Err(format!(
            "server cannot apply client-side or unknown context options: {}; configure them on the connecting client",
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
    _defaults: Option<Arc<crate::automation::RemoteTargetDefaults>>,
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
    cleanup_started: bool,
    remote_close_requests: usize,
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
                            self.spawn_close(key.clone(), entry.clone(), session.clone());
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
        let accept_downloads = request.options.context.accept_downloads;
        let defaults_timeout = request.startup_timeout;
        tokio::spawn(async move {
            match runtime::launch(request).await {
                Ok(managed) => {
                    pool.launched.fetch_add(1, Ordering::Relaxed);
                    let initialize = async {
                        if let Some(denial) = managed.license_denial() {
                            return Err(crate::automation::AutomationError::Cdp(
                                crate::cdp::CdpError::License(denial),
                            ));
                        }
                        if serde_json::to_value(managed.context().options())?
                            == serde_json::to_value(crate::automation::ContextOptions::default())?
                            && accept_downloads.is_none()
                        {
                            return Ok(None);
                        }
                        crate::automation::RemoteTargetDefaults::start(
                            managed.browser(),
                            managed.context(),
                            accept_downloads,
                            managed.receipt().download_directory.clone(),
                            defaults_timeout,
                        )
                        .await
                        .map(|defaults| Some(Arc::new(defaults)))
                    }
                    .await;
                    let defaults = match initialize {
                        Ok(defaults) => defaults,
                        Err(_) => {
                            pool.failures.fetch_add(1, Ordering::Relaxed);
                            match managed.close_with_report().await {
                                Ok(receipt) if receipt.termination_verified => {
                                    pool.record_shutdown(&receipt);
                                    entry.state.send_replace(EntryState::Failed(ApiError { status: StatusCode::BAD_GATEWAY, message: "remote target defaults could not be initialized; the browser was closed".into() }));
                                    pool.remove_if(&key, &entry).await;
                                }
                                _ => pool.retain_cleanup_failure(&entry),
                            }
                            return;
                        }
                    };
                    let mut defaults_failure = defaults.as_ref().map(|defaults| defaults.failure());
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
                        _defaults: defaults,
                    });
                    entry.state.send_replace(EntryState::Ready(session.clone()));
                    pool.arm_idle(&key, &entry, &session);
                    let weak_pool = Arc::downgrade(&pool);
                    let weak_entry = Arc::downgrade(&entry);
                    let weak_session = Arc::downgrade(&session);
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = transport.wait_closed() => {},
                            _ = async {
                                let Some(failure) = &mut defaults_failure else { std::future::pending::<()>().await; return; };
                                loop {
                                    if failure.borrow().is_some() { break; }
                                    if failure.changed().await.is_err() { break; }
                                }
                            } => {},
                        }
                        if let (Some(pool), Some(entry), Some(session)) = (
                            weak_pool.upgrade(),
                            weak_entry.upgrade(),
                            weak_session.upgrade(),
                        ) {
                            pool.spawn_close(key, entry, session);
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
                    // Explicit close/shutdown can take over a remote command
                    // whose engine acknowledgement never arrives.
                    self.spawn_close(key.to_owned(), entry.clone(), session);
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
        {
            let mut lifecycle = session
                .lifecycle
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if lifecycle.cleanup_started {
                return;
            }
            lifecycle.cleanup_started = true;
            lifecycle.closing = true;
            if let Some(task) = lifecycle.idle_task.take() {
                task.abort();
            }
        }
        // Once closure begins it owns a task independent of an HTTP caller.
        // Cancelling a request cannot strand a closing profile in the registry.
        let pool = self.clone();
        tokio::spawn(async move {
            pool.finish_close(&key, &entry, &session).await;
        });
    }

    fn record_shutdown(&self, receipt: &ShutdownReceipt) {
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
        self.record_shutdown(&receipt);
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

/// Reserve the process as soon as a remote close command is accepted by the
/// relay. Chromium can acknowledge Browser.close before its other CDP sockets
/// close; discovery must already wait for reaping at that point.
struct RemoteCloseObserver {
    pool: Weak<Pool>,
    key: String,
    entry: Arc<Entry>,
    session: Arc<Session>,
    pending: Mutex<HashSet<RemoteCloseKey>>,
    capacity: usize,
}

type RemoteCloseKey = (String, Option<String>);

struct RemoteCloseViolation {
    code: u16,
    reason: &'static str,
}

#[derive(Deserialize)]
struct RemoteCommandHeader {
    id: Option<Value>,
    method: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<Value>,
}

impl RemoteCloseObserver {
    fn new(lease: &ConnectionLease, capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            pool: lease.pool.clone(),
            key: lease.key.clone(),
            entry: lease.entry.clone(),
            session: lease.session.clone(),
            pending: Mutex::new(HashSet::new()),
            capacity,
        })
    }

    fn request(
        &self,
        id: Option<Value>,
        method: Option<&str>,
        session_id: Option<Value>,
    ) -> Result<(), RemoteCloseViolation> {
        let Some(key) = Self::key(id.as_ref(), session_id.as_ref()) else {
            return Ok(());
        };
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if pending.contains(&key) {
            return Err(RemoteCloseViolation {
                code: 1008,
                reason: "request id duplicates an outstanding Browser.close",
            });
        }
        if method != Some("Browser.close") {
            return Ok(());
        }
        let mut lifecycle = self
            .session
            .lifecycle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if lifecycle.cleanup_started {
            return Ok(());
        }
        if pending.len() >= self.capacity {
            return Err(RemoteCloseViolation {
                code: 1013,
                reason: "outstanding Browser.close request budget exceeded",
            });
        }
        pending.insert(key);
        lifecycle.remote_close_requests += 1;
        lifecycle.closing = true;
        if let Some(task) = lifecycle.idle_task.take() {
            task.abort();
        }
        Ok(())
    }

    fn key(id: Option<&Value>, session_id: Option<&Value>) -> Option<RemoteCloseKey> {
        let id = id.filter(|id| id.is_i64() || id.is_u64())?;
        let session_id = match session_id.filter(|value| !value.is_null()) {
            Some(value) => Some(value.as_str()?.to_owned()),
            None => None,
        };
        Some((id.to_string(), session_id))
    }

    fn request_text(&self, text: &str) -> Result<(), RemoteCloseViolation> {
        // Deserialize just the envelope: large evaluation/input parameters are
        // skipped without constructing a second copy of their JSON values.
        if let Ok(command) = serde_json::from_str::<RemoteCommandHeader>(text) {
            self.request(command.id, command.method.as_deref(), command.session_id)?;
        }
        Ok(())
    }

    fn request_value(&self, command: &Value) -> Result<(), RemoteCloseViolation> {
        self.request(
            command.get("id").cloned(),
            command.get("method").and_then(Value::as_str),
            command.get("sessionId").filter(|id| !id.is_null()).cloned(),
        )
    }

    fn reply_text(&self, text: &str) {
        let waiting = !self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty();
        if waiting && let Ok(value) = serde_json::from_str::<Value>(text) {
            self.reply(&value);
        }
    }

    /// Called after the original response has been flushed to the client. The
    /// closing reservation precedes that response; cleanup can now close the
    /// relay without losing the successful command acknowledgement.
    fn reply(&self, value: &Value) {
        if value.get("result").is_none() && value.get("error").is_none() {
            return;
        }
        let Some(key) = Self::key(value.get("id"), value.get("sessionId")) else {
            return;
        };
        let matched = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&key);
        if !matched {
            return;
        }
        let Some(pool) = self.pool.upgrade() else {
            return;
        };
        let rejected = value.get("error").is_some() && !self.session.transport.is_closed();
        if !rejected {
            // Latch cleanup before releasing this reservation: a concurrent
            // rejection must not observe zero pending requests in between.
            pool.spawn_close(self.key.clone(), self.entry.clone(), self.session.clone());
        }
        let available = {
            let mut lifecycle = self
                .session
                .lifecycle
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            lifecycle.remote_close_requests -= 1;
            if rejected && !lifecycle.cleanup_started && lifecycle.remote_close_requests == 0 {
                // Only the final rejected request may undo reservations from
                // this or other relay connections. Active cleanup never resets.
                lifecycle.closing = false;
                self.entry
                    .state
                    .send_replace(EntryState::Ready(self.session.clone()));
                true
            } else {
                false
            }
        };
        if available {
            pool.arm_idle(&self.key, &self.entry, &self.session);
        }
    }
}

impl Drop for RemoteCloseObserver {
    fn drop(&mut self) {
        let pending = self
            .pending
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .len();
        if pending != 0 {
            // The client/engine may disconnect after accepting the command but
            // before replying. Cleanup ownership must outlive that connection.
            if let Some(pool) = self.pool.upgrade() {
                pool.spawn_close(self.key.clone(), self.entry.clone(), self.session.clone());
            }
            self.session
                .lifecycle
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remote_close_requests -= pending;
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
    if let Some(defaults) = &session._defaults {
        let visible = futures_util::future::try_join_all(targets.iter().map(|target| async {
            let Some(id) = target.get("id").and_then(Value::as_str) else {
                return Ok(true);
            };
            defaults.wait_target(id).await.map(|status| {
                !matches!(
                    status,
                    crate::automation::RemoteTargetStatus::Internal
                        | crate::automation::RemoteTargetStatus::Gone
                )
            })
        }))
        .await
        .map_err(|_| ApiError::unavailable("target defaults are unavailable"))?;
        let mut statuses = visible.into_iter();
        targets.retain(|_| statuses.next().unwrap_or(false));
    }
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
        if let Some(defaults) = &session._defaults {
            let status = defaults
                .wait_target(path.trim_start_matches("page/"))
                .await
                .map_err(|_| ApiError::unavailable("target defaults are unavailable"))?;
            if matches!(
                status,
                crate::automation::RemoteTargetStatus::Internal
                    | crate::automation::RemoteTargetStatus::Gone
            ) {
                return Err(ApiError {
                    status: StatusCode::NOT_FOUND,
                    message: "target is not externally available".into(),
                });
            }
        }
        endpoint.set_path(&format!("/devtools/{path}"));
    }
    let stop = session.shutdown.subscribe();
    let budget = pool.options.max_message_bytes;
    let commands = pool.options.max_in_flight_commands;
    Ok(upgrade
        .max_message_size(budget)
        .max_frame_size(budget)
        .on_upgrade(move |socket| {
            proxy_socket(socket, endpoint.to_string(), stop, lease, budget, commands)
        }))
}

async fn proxy_socket(
    client: WebSocket,
    endpoint: String,
    mut stop: watch::Receiver<bool>,
    lease: ConnectionLease,
    max_message_bytes: usize,
    max_in_flight_commands: usize,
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
    let remote_close = RemoteCloseObserver::new(&lease, max_in_flight_commands);
    if let Some(defaults) = &lease.session._defaults {
        proxy_socket_with_defaults(
            client_sink,
            client_stream,
            engine_sink,
            engine_stream,
            stop,
            defaults.clone(),
            max_message_bytes,
            max_in_flight_commands,
            Some(remote_close),
        )
        .await;
        return;
    }
    let to_engine = async {
        while let Some(Ok(message)) = client_stream.next().await {
            let message = match message {
                ClientMessage::Text(value) => {
                    if let Err(error) = remote_close.request_text(&value) {
                        return Some(error);
                    }
                    EngineMessage::Text(value.to_string().into())
                }
                ClientMessage::Binary(value) => EngineMessage::Binary(value),
                ClientMessage::Ping(value) => EngineMessage::Ping(value),
                ClientMessage::Pong(value) => EngineMessage::Pong(value),
                ClientMessage::Close(_) => break,
            };
            if engine_sink.send(message).await.is_err() {
                break;
            }
        }
        None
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
            let reply = match &message {
                ClientMessage::Text(text) => Some(text.clone()),
                _ => None,
            };
            if client_sink.send(message).await.is_err() {
                break;
            }
            if let Some(reply) = reply {
                remote_close.reply_text(&reply);
            }
        }
    };
    let violation = tokio::select! { result = to_engine => result, _ = to_client => None, _ = stop.changed() => None };
    // Transfer any accepted close to the independent process owner before a
    // slow peer can delay the final WebSocket close-frame flush.
    drop(remote_close);
    if let Some(violation) = violation {
        let _ = client_sink
            .send(ClientMessage::Close(Some(axum::extract::ws::CloseFrame {
                code: violation.code,
                reason: violation.reason.into(),
            })))
            .await;
    }
}

struct ProxyRequest {
    original_id: Option<Value>,
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

#[derive(Default)]
struct ProxyIds {
    next: AtomicU64,
    pending: Mutex<HashMap<u64, ProxyRequest>>,
}

impl ProxyIds {
    fn command(
        &self,
        mut command: Value,
        original_id: Option<Value>,
        permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> Option<EngineMessage> {
        let id = self.next.fetch_add(1, Ordering::Relaxed).checked_add(1)?;
        if id > i32::MAX as u64 {
            return None;
        }
        command["id"] = json!(id);
        self.pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                id,
                ProxyRequest {
                    original_id,
                    _permit: permit,
                },
            );
        Some(EngineMessage::Text(command.to_string().into()))
    }
    fn response(&self, response: &mut Value) -> bool {
        let Some(id) = response.get("id").and_then(Value::as_u64) else {
            return true;
        };
        match self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&id)
        {
            Some(ProxyRequest {
                original_id: Some(original),
                ..
            }) => {
                response["id"] = original;
                true
            }
            Some(ProxyRequest {
                original_id: None, ..
            }) => false,
            None => true,
        }
    }
}

type EngineSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
enum RelayReady {
    Target(
        String,
        crate::automation::Result<crate::automation::RemoteTargetStatus>,
    ),
    List(crate::automation::Result<Value>, usize),
}
type TargetReadyFuture = Pin<Box<dyn Future<Output = RelayReady> + Send>>;

fn message_target(value: &Value, sessions: &HashMap<String, String>) -> Option<String> {
    value
        .pointer("/params/targetInfo/targetId")
        .and_then(Value::as_str)
        .or_else(|| value.pointer("/params/targetId").and_then(Value::as_str))
        .or_else(|| {
            value
                .pointer("/result/targetInfo/targetId")
                .and_then(Value::as_str)
        })
        .or_else(|| value.pointer("/result/targetId").and_then(Value::as_str))
        .map(str::to_owned)
        .or_else(|| {
            value
                .get("sessionId")
                .and_then(Value::as_str)
                .and_then(|session| sessions.get(session))
                .cloned()
        })
        .or_else(|| {
            value
                .pointer("/params/sessionId")
                .and_then(Value::as_str)
                .and_then(|session| sessions.get(session))
                .cloned()
        })
}

#[allow(clippy::too_many_arguments)]
async fn proxy_socket_with_defaults(
    mut client_sink: futures_util::stream::SplitSink<WebSocket, ClientMessage>,
    mut client_stream: futures_util::stream::SplitStream<WebSocket>,
    mut engine_sink: futures_util::stream::SplitSink<EngineSocket, EngineMessage>,
    mut engine_stream: futures_util::stream::SplitStream<EngineSocket>,
    mut stop: watch::Receiver<bool>,
    defaults: Arc<crate::automation::RemoteTargetDefaults>,
    budget: usize,
    max_in_flight_commands: usize,
    remote_close: Option<Arc<RemoteCloseObserver>>,
) {
    use crate::automation::RemoteTargetStatus;
    let ids = Arc::new(ProxyIds::default());
    let capacity = Arc::new(tokio::sync::Semaphore::new(max_in_flight_commands));
    let (outbound, mut messages) = tokio::sync::mpsc::channel(max_in_flight_commands);
    let writing = async {
        while let Some(message) = messages.recv().await {
            if engine_sink.send(message).await.is_err() {
                break;
            }
        }
    };
    let send = outbound.clone();
    let command_ids = ids.clone();
    let command_close = remote_close.clone();
    let from_client = async move {
        while let Some(Ok(message)) = client_stream.next().await {
            let message = match message {
                ClientMessage::Text(text) => {
                    if let Ok(value) = serde_json::from_str::<Value>(&text)
                        && let Some(id) = value
                            .get("id")
                            .filter(|id| id.is_i64() || id.is_u64())
                            .cloned()
                    {
                        if let Some(close) = &command_close
                            && let Err(error) = close.request_value(&value)
                        {
                            return Some(error);
                        }
                        let Ok(permit) = capacity.clone().acquire_owned().await else {
                            break;
                        };
                        let Some(message) = command_ids.command(value, Some(id), Some(permit))
                        else {
                            break;
                        };
                        message
                    } else {
                        EngineMessage::Text(text.to_string().into())
                    }
                }
                ClientMessage::Binary(value) => EngineMessage::Binary(value),
                ClientMessage::Ping(value) => EngineMessage::Ping(value),
                ClientMessage::Pong(value) => EngineMessage::Pong(value),
                ClientMessage::Close(_) => break,
            };
            if send.send(message).await.is_err() {
                break;
            }
        }
        None
    };
    let to_client = async {
        let mut waiting = FuturesUnordered::<TargetReadyFuture>::new();
        let mut queued = HashMap::<String, VecDeque<Value>>::new();
        let mut sessions = HashMap::<String, String>::new();
        let mut initialized = HashMap::<String, RemoteTargetStatus>::new();
        let mut buffered = 0usize;
        loop {
            let values = tokio::select! {
                completed = waiting.next(), if !waiting.is_empty() => {
                    match completed {
                        Some(RelayReady::Target(target, Ok(status))) => {
                            initialized.insert(target.clone(), status);
                            let values = queued.remove(&target).unwrap_or_default();
                            for value in &values { buffered = buffered.saturating_sub(value.to_string().len()); }
                            values
                        }
                        Some(RelayReady::List(Ok(value), size)) => { buffered = buffered.saturating_sub(size); VecDeque::from([value]) },
                        _ => { let _ = client_sink.send(ClientMessage::Close(Some(axum::extract::ws::CloseFrame { code: 1011, reason: "target defaults initialization failed".into() }))).await; break; }
                    }
                }
                message = engine_stream.next() => {
                    let Some(Ok(message)) = message else { break; };
                    match message {
                        EngineMessage::Text(text) => {
                            let Ok(mut value) = serde_json::from_str::<Value>(&text) else { if client_sink.send(ClientMessage::Text(text.to_string().into())).await.is_err() { break; } continue; };
                            if !ids.response(&mut value) { continue; }
                            if let Some(infos) = value.pointer("/result/targetInfos").and_then(Value::as_array) {
                                let targets: Vec<String> = infos.iter().filter_map(|info| info.get("targetId").and_then(Value::as_str).map(str::to_owned)).collect();
                                let size = value.to_string().len(); buffered = buffered.saturating_add(size);
                                if buffered > budget { let _ = client_sink.send(ClientMessage::Close(Some(axum::extract::ws::CloseFrame { code: 1013, reason: "target initialization buffer budget exceeded".into() }))).await; break; }
                                let defaults = defaults.clone();
                                waiting.push(Box::pin(async move {
                                    let statuses = futures_util::future::try_join_all(targets.iter().map(|target| defaults.wait_target(target))).await;
                                    let result = statuses.map(|statuses| {
                                        let statuses: HashMap<String, RemoteTargetStatus> = targets.into_iter().zip(statuses).collect();
                                        if let Some(infos) = value.pointer_mut("/result/targetInfos").and_then(Value::as_array_mut) {
                                            infos.retain(|info| !matches!(info.get("targetId").and_then(Value::as_str).and_then(|id| statuses.get(id)), Some(RemoteTargetStatus::Internal | RemoteTargetStatus::Gone)));
                                        }
                                        value
                                    });
                                    RelayReady::List(result, size)
                                }));
                                continue;
                            }
                            let method = value.get("method").and_then(Value::as_str).unwrap_or("");
                            if method == "Target.attachedToTarget" && let (Some(session), Some(target)) = (value.pointer("/params/sessionId").and_then(Value::as_str), value.pointer("/params/targetInfo/targetId").and_then(Value::as_str)) { sessions.insert(session.to_owned(), target.to_owned()); }
                            let target = message_target(&value, &sessions);
                            let gate = matches!(method, "Target.attachedToTarget" | "Target.targetCreated" | "Target.targetInfoChanged") || value.pointer("/result/targetId").is_some() || value.pointer("/result/targetInfo").is_some();
                            if let Some(target) = target && (gate || queued.contains_key(&target)) && !initialized.contains_key(&target) {
                                if !queued.contains_key(&target) {
                                    let owned = defaults.clone(); let key = target.clone();
                                    waiting.push(Box::pin(async move { let result = owned.wait_target(&key).await; RelayReady::Target(key, result) }));
                                }
                                buffered = buffered.saturating_add(value.to_string().len());
                                if buffered > budget { let _ = client_sink.send(ClientMessage::Close(Some(axum::extract::ws::CloseFrame { code: 1013, reason: "target initialization buffer budget exceeded".into() }))).await; break; }
                                queued.entry(target).or_default().push_back(value); continue;
                            }
                            VecDeque::from([value])
                        }
                        EngineMessage::Binary(value) => { if client_sink.send(ClientMessage::Binary(value)).await.is_err() { break; } continue; },
                        EngineMessage::Ping(value) => { if client_sink.send(ClientMessage::Ping(value)).await.is_err() { break; } continue; },
                        EngineMessage::Pong(value) => { if client_sink.send(ClientMessage::Pong(value)).await.is_err() { break; } continue; },
                        EngineMessage::Close(_) => break,
                        EngineMessage::Frame(_) => continue,
                    }
                }
            };
            for value in values {
                let method = value.get("method").and_then(Value::as_str).unwrap_or("");
                let target = message_target(&value, &sessions);
                let internal = target.as_ref().and_then(|target| initialized.get(target))
                    == Some(&RemoteTargetStatus::Internal);
                if internal
                    && method == "Target.attachedToTarget"
                    && let Some(session) =
                        value.pointer("/params/sessionId").and_then(Value::as_str)
                {
                    for command in [
                        json!({"method": "Runtime.runIfWaitingForDebugger", "params": {}, "sessionId": session}),
                        json!({"method": "Target.detachFromTarget", "params": {"sessionId": session}}),
                    ] {
                        let Some(command) = ids.command(command, None, None) else {
                            return;
                        };
                        if outbound.send(command).await.is_err() {
                            return;
                        }
                    }
                }
                if method == "Target.detachedFromTarget"
                    && let Some(session) =
                        value.pointer("/params/sessionId").and_then(Value::as_str)
                {
                    sessions.remove(session);
                }
                if method == "Target.targetDestroyed"
                    && let Some(target) = &target
                {
                    initialized.remove(target);
                }
                if !internal {
                    if client_sink
                        .send(ClientMessage::Text(value.to_string().into()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    if let Some(close) = &remote_close {
                        close.reply(&value);
                    }
                }
            }
        }
    };
    let violation = tokio::select! { _ = writing => None, result = from_client => result, _ = to_client => None, _ = stop.changed() => None };
    drop(remote_close);
    if let Some(violation) = violation {
        let _ = client_sink
            .send(ClientMessage::Close(Some(axum::extract::ws::CloseFrame {
                code: violation.code,
                reason: violation.reason.into(),
            })))
            .await;
    }
}

#[cfg(test)]
mod relay_tests {
    use super::*;
    use crate::automation::{
        Browser, ContextOptions, OriginStorage, RemoteTargetDefaults, StorageEntry, StorageState,
    };
    use tokio::sync::mpsc;

    fn send(peers: &HashMap<usize, mpsc::UnboundedSender<Value>>, peer: usize, value: Value) {
        if let Some(sender) = peers.get(&peer) {
            let _ = sender.send(value);
        }
    }
    fn answer(
        peers: &HashMap<usize, mpsc::UnboundedSender<Value>>,
        peer: usize,
        request: &Value,
        result: Value,
    ) {
        send(
            peers,
            peer,
            json!({"id": request["id"], "sessionId": request["sessionId"], "result": result}),
        );
    }
    fn navigate(
        peers: &HashMap<usize, mpsc::UnboundedSender<Value>>,
        peer: usize,
        request: &Value,
    ) {
        answer(
            peers,
            peer,
            request,
            json!({"frameId": "frame", "loaderId": "loader"}),
        );
        send(
            peers,
            peer,
            json!({"method": "Fetch.requestPaused", "sessionId": request["sessionId"], "params": {"requestId": "navigation"}}),
        );
    }

    // Protocol fixture: navigation cannot finish until both independently
    // attached CDP clients resume the storage helper. No rendering is simulated.
    async fn bridge_engine(listener: TcpListener, recorded: Arc<Mutex<Vec<(usize, Value)>>>) {
        let (commands, mut incoming) = mpsc::unbounded_channel::<(usize, Value)>();
        let mut connections = tokio::task::JoinSet::new();
        let mut peers = HashMap::new();
        let mut auto_attach = std::collections::HashSet::new();
        let mut targets = HashMap::<String, Value>::new();
        let mut sessions = HashMap::<String, String>::new();
        let mut resumed = std::collections::HashSet::new();
        let mut pending_navigation = Vec::<(usize, Value)>::new();
        let mut helper = 0usize;
        let mut next_peer = 0usize;
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((tcp, _)) = accepted else { break; };
                    let peer = next_peer; next_peer += 1;
                    let (events, mut outgoing) = mpsc::unbounded_channel::<Value>(); peers.insert(peer, events);
                    let commands = commands.clone();
                    connections.spawn(async move {
                        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                        loop { tokio::select! {
                            message = socket.next() => match message { Some(Ok(EngineMessage::Text(text))) => { let _ = commands.send((peer, serde_json::from_str(&text).unwrap())); }, _ => break },
                            event = outgoing.recv() => { let Some(event) = event else { break; }; if socket.send(EngineMessage::Text(event.to_string().into())).await.is_err() { break; } }
                        } }
                    });
                }
                command = incoming.recv() => {
                    let Some((peer, request)) = command else { break; };
                    recorded.lock().unwrap().push((peer, request.clone()));
                    let session = request["sessionId"].as_str().unwrap_or("").to_owned();
                    let result = match request["method"].as_str().unwrap() {
                        "Browser.getVersion" => json!({"userAgent": "WireFixture/1.0"}),
                        "Target.getBrowserContexts" => json!({"browserContextIds": ["isolated"]}),
                        "Target.setAutoAttach" => { if session.is_empty() && request["params"]["autoAttach"] == true { auto_attach.insert(peer); } json!({}) },
                        "Target.getTargetInfo" => { let target = request["params"]["targetId"].as_str().unwrap_or("browser"); json!({"targetInfo": targets.get(target).cloned().unwrap_or_else(|| json!({"targetId": target, "type": "browser"}))}) },
                        "Target.getTargets" => { let mut infos: Vec<Value> = targets.values().cloned().collect(); infos.push(json!({"targetId": "browser", "type": "browser"})); json!({"targetInfos": infos}) },
                        "Target.createTarget" => {
                            let target = if peer == 0 { helper += 1; format!("helper-{helper}") } else { "user-page".into() };
                            let info = json!({"targetId": target, "type": "page", "url": "about:blank", "browserContextId": request["params"]["browserContextId"]});
                            targets.insert(target.clone(), info.clone());
                            for attached_peer in &auto_attach {
                                let session = format!("auto-{attached_peer}-{target}"); sessions.insert(session.clone(), target.clone());
                                send(&peers, *attached_peer, json!({"method": "Target.targetCreated", "params": {"targetInfo": info}}));
                                send(&peers, *attached_peer, json!({"method": "Target.attachedToTarget", "params": {"sessionId": session, "targetInfo": info, "waitingForDebugger": true}}));
                            }
                            json!({"targetId": target})
                        }
                        "Target.attachToTarget" => { let target = request["params"]["targetId"].as_str().unwrap(); let session = format!("control-{target}"); sessions.insert(session.clone(), target.to_owned()); json!({"sessionId": session}) },
                        "Runtime.runIfWaitingForDebugger" => {
                            resumed.insert(session.clone()); let mut remaining = Vec::new();
                            for (pending_peer, pending) in pending_navigation.drain(..) {
                                let target = sessions.get(pending["sessionId"].as_str().unwrap()).unwrap();
                                if auto_attach.iter().all(|peer| resumed.contains(&format!("auto-{peer}-{target}"))) { navigate(&peers, pending_peer, &pending); } else { remaining.push((pending_peer, pending)); }
                            }
                            pending_navigation = remaining; json!({})
                        }
                        "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": "frame"}}}),
                        "Page.createIsolatedWorld" => json!({"executionContextId": 1}),
                        "Page.navigate" => {
                            let target = sessions.get(&session).unwrap();
                            if auto_attach.iter().all(|peer| resumed.contains(&format!("auto-{peer}-{target}"))) { navigate(&peers, peer, &request); } else { pending_navigation.push((peer, request)); }
                            continue;
                        }
                        "Fetch.fulfillRequest" => { send(&peers, peer, json!({"method": "Page.lifecycleEvent", "sessionId": session, "params": {"frameId": "frame", "loaderId": "loader", "name": "load"}})); json!({}) },
                        "Runtime.evaluate" => {
                            let expression = request["params"]["expression"].as_str().unwrap();
                            let value = if expression.contains("if (!/^https?") { Value::Null } else if expression.contains("Object.keys(localStorage)") { json!({"origin": "https://storage.test", "localStorage": [{"name": "saved", "value": "seeded"}]}) } else { json!(true) };
                            json!({"result": {"type": "object", "value": value}})
                        }
                        "Target.closeTarget" => {
                            let target = request["params"]["targetId"].as_str().unwrap();
                            // Keep the later helper in the discovery snapshot,
                            // modeling a list captured just before its closure.
                            if auto_attach.is_empty() { targets.remove(target); }
                            for attached_peer in &auto_attach {
                                send(&peers, *attached_peer, json!({"method": "Target.detachedFromTarget", "params": {"sessionId": format!("auto-{attached_peer}-{target}"), "targetId": target}}));
                                send(&peers, *attached_peer, json!({"method": "Target.targetDestroyed", "params": {"targetId": target}}));
                            }
                            json!({"success": true})
                        }
                        "Target.detachFromTarget" => { send(&peers, peer, json!({"method": "Target.detachedFromTarget", "params": {"sessionId": request["params"]["sessionId"]}})); json!({}) },
                        _ => json!({}),
                    };
                    answer(&peers, peer, &request, result);
                }
            }
        }
    }

    #[tokio::test]
    async fn independent_remote_attachment_resumes_hidden_helpers_before_exposing_initialized_pages()
     {
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}/engine", backend.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let backend_worker = tokio::spawn(bridge_engine(backend, requests.clone()));
        let browser = Browser::connect(&endpoint).await.unwrap();
        let context = browser
            .default_context(ContextOptions {
                offline: true,
                java_script_enabled: Some(false),
                storage_state: Some(StorageState {
                    cookies: Vec::new(),
                    origins: vec![OriginStorage {
                        origin: "https://storage.test".into(),
                        indexed_db: None,
                        local_storage: vec![StorageEntry {
                            name: "saved".into(),
                            value: "seeded".into(),
                        }],
                    }],
                }),
                ..Default::default()
            })
            .await
            .unwrap();
        let bridge = Arc::new(
            RemoteTargetDefaults::start(&browser, &context, None, None, Duration::from_secs(3))
                .await
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let public = format!("ws://{}/relay", listener.local_addr().unwrap());
        let route_bridge = bridge.clone();
        let (stop, _) = watch::channel(false);
        let route_stop = stop.clone();
        let router = Router::new().route(
            "/relay",
            get(move |upgrade: WebSocketUpgrade| {
                let endpoint = endpoint.clone();
                let bridge = route_bridge.clone();
                let stop = route_stop.subscribe();
                async move {
                    upgrade.on_upgrade(move |socket| async move {
                        let (engine, _) = tokio_tungstenite::connect_async(endpoint).await.unwrap();
                        let (sink, stream) = socket.split();
                        let (engine_sink, engine_stream) = engine.split();
                        proxy_socket_with_defaults(
                            sink,
                            stream,
                            engine_sink,
                            engine_stream,
                            stop,
                            bridge,
                            1024 * 1024,
                            1,
                            None,
                        )
                        .await;
                    })
                }
            }),
        );
        let frontend = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let (mut socket, _) = tokio_tungstenite::connect_async(public).await.unwrap();
        socket.send(EngineMessage::Text(json!({"id": 73, "method": "Target.setAutoAttach", "params": {"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}}).to_string().into())).await.unwrap();
        let setup: Value =
            serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(setup["id"], 73);
        for request in [
            json!({"id": 1, "method": "Target.createTarget", "params": {"url": "about:blank", "browserContextId": "isolated"}}),
            json!({"id": 2, "method": "Browser.getVersion", "params": {}}),
        ] {
            socket
                .send(EngineMessage::Text(request.to_string().into()))
                .await
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut replies = std::collections::HashSet::new();
            let mut attached = false;
            while replies.len() != 2 || !attached {
                let message = socket.next().await.unwrap().unwrap();
                let value: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                assert!(
                    !value.to_string().contains("helper-"),
                    "internal target escaped: {value}"
                );
                if let Some(id) = value["id"].as_u64() {
                    assert!([1, 2].contains(&id), "internal response escaped: {value}");
                    replies.insert(id);
                }
                if value["method"] == "Target.attachedToTarget" {
                    attached = true;
                    assert_eq!(value["params"]["sessionId"], "auto-1-user-page");
                }
            }
        })
        .await
        .unwrap();
        socket
            .send(EngineMessage::Text(
                json!({"id": 3, "method": "Target.getTargets", "params": {}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let listed = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let message = socket.next().await.unwrap().unwrap();
                let value: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                if value["id"] == 3 {
                    break value;
                }
                assert!(!value.to_string().contains("helper-"));
            }
        })
        .await
        .unwrap();
        assert!(!listed.to_string().contains("helper-2"));
        assert!(
            listed["result"]["targetInfos"]
                .as_array()
                .unwrap()
                .iter()
                .any(|info| info["type"] == "browser"),
            "unhandled target types must pass through"
        );
        {
            let requests = requests.lock().unwrap();
            assert!(
                requests
                    .iter()
                    .filter(
                        |(peer, request)| *peer == 0 && request["method"] == "Target.createTarget"
                    )
                    .all(|(_, request)| request["params"]["background"] == true),
                "internal storage helpers must not take foreground ownership"
            );
            assert!(
                !requests.iter().any(|(_, request)| request["method"]
                    == "Emulation.setFocusEmulationEnabled"
                    && request["sessionId"]
                        .as_str()
                        .is_some_and(|session| session.starts_with("control-helper-"))),
                "storage helpers must not enable focus emulation"
            );
            let restore = requests
                .iter()
                .position(|(peer, request)| {
                    *peer == 0
                        && request["sessionId"] == "control-helper-2"
                        && request["params"]["expression"]
                            .as_str()
                            .is_some_and(|value| value.contains("localStorage.setItem"))
                })
                .unwrap();
            let resume = requests
                .iter()
                .position(|(peer, request)| {
                    *peer == 0
                        && request["sessionId"] == "auto-0-user-page"
                        && request["method"] == "Runtime.runIfWaitingForDebugger"
                })
                .unwrap();
            assert!(
                restore < resume,
                "storage restore must precede author script execution"
            );
            for method in [
                "Network.emulateNetworkConditions",
                "Emulation.setScriptExecutionDisabled",
            ] {
                assert!(requests[..resume].iter().any(|(peer, request)| *peer == 0
                    && request["sessionId"] == "auto-0-user-page"
                    && request["method"] == method));
                assert!(
                    !requests
                        .iter()
                        .any(|(_, request)| request["sessionId"] == "control-helper-2"
                            && request["method"] == method)
                );
            }
            assert!(requests.iter().any(|(peer, request)| *peer == 1
                && request["sessionId"] == "auto-1-helper-2"
                && request["method"] == "Runtime.runIfWaitingForDebugger"));
            assert!(requests.iter().any(|(peer, request)| *peer == 1
                && request["params"]["sessionId"] == "auto-1-helper-2"
                && request["method"] == "Target.detachFromTarget"));
        }
        socket.close(None).await.unwrap();
        stop.send_replace(true);
        frontend.abort();
        drop(bridge);
        browser.disconnect();
        backend_worker.abort();
    }
}
