//! Asynchronous Chrome DevTools Protocol transport.
//!
//! This module speaks an engine's advertised protocol; it does not implement
//! Chromium's rendering, fingerprint patches, or detection-service behavior.
//! Requests are multiplexed by ID, cancellation removes pending work, and slow
//! event consumers receive an explicit lag error instead of silent data loss.

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot, watch};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum CdpError {
    #[error(transparent)]
    License(#[from] crate::engine::LicenseDenial),
    #[error("invalid CDP configuration: {0}")]
    Configuration(String),
    #[error("CDP transport failed: {0}")]
    Transport(String),
    #[error("CDP connection closed")]
    Closed,
    #[error("CDP command {method} timed out after {timeout_ms} ms")]
    Timeout { method: String, timeout_ms: u64 },
    #[error("CDP command {method} failed ({code}): {message}")]
    Protocol {
        method: String,
        code: i64,
        message: String,
        data: Option<Value>,
    },
    #[error("invalid CDP response: {0}")]
    InvalidResponse(String),
    #[error("CDP event receiver missed {0} events; resynchronize state")]
    EventLagged(u64),
}

pub type Result<T> = std::result::Result<T, CdpError>;

#[derive(Clone)]
pub struct CdpOptions {
    pub connect_timeout: Duration,
    pub command_timeout: Duration,
    /// Bounded event backlog per subscriber; overflow is an explicit error.
    pub event_capacity: usize,
    /// Bound queued writes without dropping commands under backpressure.
    pub outgoing_capacity: usize,
    /// Maximum simultaneous commands, including queued writes. Additional
    /// callers await a permit within their existing command deadline.
    pub in_flight_capacity: usize,
    /// A larger screenshot/PDF can opt into a larger protocol message budget.
    pub max_message_bytes: usize,
    /// Optional gateway authentication, sent only as an HTTP upgrade header.
    /// Never placed in endpoint URLs or Debug output.
    pub bearer_token: Option<String>,
}

impl std::fmt::Debug for CdpOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdpOptions")
            .field("connect_timeout", &self.connect_timeout)
            .field("command_timeout", &self.command_timeout)
            .field("event_capacity", &self.event_capacity)
            .field("outgoing_capacity", &self.outgoing_capacity)
            .field("in_flight_capacity", &self.in_flight_capacity)
            .field("max_message_bytes", &self.max_message_bytes)
            .field("authenticated", &self.bearer_token.is_some())
            .finish()
    }
}

impl Default for CdpOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(15),
            command_timeout: Duration::from_secs(30),
            event_capacity: 1024,
            outgoing_capacity: 128,
            in_flight_capacity: 256,
            max_message_bytes: 64 * 1024 * 1024,
            bearer_token: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CdpEvent {
    pub method: String,
    #[serde(default)]
    pub params: Value,
    #[serde(rename = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

struct Pending {
    method: String,
    reply: oneshot::Sender<Result<Value>>,
}

struct State {
    pending: Mutex<HashMap<u64, Pending>>,
    events: broadcast::Sender<CdpEvent>,
    closed: AtomicBool,
}

impl State {
    fn fail_all(&self, error: CdpError) {
        self.closed.store(true, Ordering::Release);
        let pending = std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()));
        for request in pending.into_values() {
            let _ = request.reply.send(Err(error.clone()));
        }
    }
}

struct Handle {
    state: Arc<State>,
    outbound: mpsc::Sender<Message>,
    shutdown: watch::Sender<bool>,
    tasks: Vec<tokio::task::AbortHandle>,
    next_id: AtomicU64,
    in_flight: Arc<Semaphore>,
    options: CdpOptions,
    license_guard: Mutex<Option<crate::engine::LicenseGuard>>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.state.fail_all(CdpError::Closed);
        let _ = self.shutdown.send(true);
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// A cheap clone shares one connection and a globally unique request ID space.
#[derive(Clone)]
pub struct CdpClient {
    handle: Arc<Handle>,
}

impl std::fmt::Debug for CdpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdpClient")
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

struct RequestGuard {
    state: Arc<State>,
    id: u64,
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.state
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

impl CdpClient {
    pub async fn connect(endpoint: &str, options: CdpOptions) -> Result<Self> {
        crate::init_tls();
        let url = url::Url::parse(endpoint)
            .map_err(|_| CdpError::Configuration("invalid WebSocket URL".into()))?;
        if !matches!(url.scheme(), "ws" | "wss") || url.host().is_none() {
            return Err(CdpError::Configuration(
                "endpoint must be ws:// or wss:// with a host".into(),
            ));
        }
        if options.event_capacity == 0
            || options.outgoing_capacity == 0
            || options.in_flight_capacity == 0
            || options.max_message_bytes == 0
            || options.in_flight_capacity > Semaphore::MAX_PERMITS
            || options.command_timeout.is_zero()
            || options.connect_timeout.is_zero()
        {
            return Err(CdpError::Configuration(
                "timeouts and queue/message capacities must be positive".into(),
            ));
        }
        let mut config = WebSocketConfig::default();
        config.max_message_size = Some(options.max_message_bytes);
        config.max_frame_size = Some(options.max_message_bytes);
        let mut upgrade = endpoint
            .into_client_request()
            .map_err(|_| CdpError::Configuration("invalid WebSocket upgrade request".into()))?;
        if let Some(token) = &options.bearer_token {
            if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
                return Err(CdpError::Configuration(
                    "bearer token must be nonempty printable ASCII without whitespace".into(),
                ));
            }
            let value = format!("Bearer {token}")
                .parse()
                .map_err(|_| CdpError::Configuration("invalid bearer token header".into()))?;
            upgrade.headers_mut().insert(
                tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
                value,
            );
        }
        let (stream, _) = tokio::time::timeout(
            options.connect_timeout,
            connect_async_with_config(upgrade, Some(config), false),
        )
        .await
        .map_err(|_| CdpError::Timeout {
            method: "connect".into(),
            timeout_ms: duration_ms(options.connect_timeout),
        })?
        .map_err(|e| CdpError::Transport(e.to_string()))?;
        let (mut writer, mut reader) = stream.split();
        let (outbound, mut outgoing) = mpsc::channel(options.outgoing_capacity);
        let (events, _) = broadcast::channel(options.event_capacity);
        let (shutdown, mut writer_shutdown) = watch::channel(false);
        let mut reader_shutdown = shutdown.subscribe();
        let state = Arc::new(State {
            pending: Mutex::new(HashMap::new()),
            events,
            closed: AtomicBool::new(false),
        });

        let writer_state = state.clone();
        let writer_stop = shutdown.clone();
        let writer_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = writer_shutdown.changed() => {
                        let _ = tokio::time::timeout(Duration::from_secs(1), writer.close()).await;
                        break;
                    }
                    message = outgoing.recv() => {
                        let Some(message) = message else { break; };
                        let result = tokio::select! {
                            biased;
                            _ = writer_shutdown.changed() => break,
                            result = writer.send(message) => result,
                        };
                        if let Err(error) = result {
                            writer_state.fail_all(CdpError::Transport(error.to_string()));
                            let _ = writer_stop.send(true);
                            break;
                        }
                    }
                }
            }
        });

        let reader_state = state.clone();
        let reader_stop = shutdown.clone();
        let pong_sender = outbound.clone();
        let reader_task = tokio::spawn(async move {
            let failure = loop {
                let next = tokio::select! {
                    biased;
                    _ = reader_shutdown.changed() => break CdpError::Closed,
                    next = reader.next() => next,
                };
                let message = match next {
                    None | Some(Ok(Message::Close(_))) => break CdpError::Closed,
                    Some(Err(error)) => break CdpError::Transport(error.to_string()),
                    Some(Ok(message)) => message,
                };
                match message {
                    Message::Text(text) => {
                        let value: Value = match serde_json::from_str(&text) {
                            Ok(value) => value,
                            Err(_) => {
                                break CdpError::InvalidResponse("non-JSON text message".into());
                            }
                        };
                        if let Some(id) = value.get("id").and_then(Value::as_u64) {
                            let request = reader_state
                                .pending
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&id);
                            if let Some(request) = request {
                                let result = if let Some(error) = value.get("error") {
                                    Err(CdpError::Protocol {
                                        method: request.method,
                                        code: error
                                            .get("code")
                                            .and_then(Value::as_i64)
                                            .unwrap_or(-1),
                                        message: error
                                            .get("message")
                                            .and_then(Value::as_str)
                                            .unwrap_or("unspecified protocol error")
                                            .to_owned(),
                                        data: error.get("data").cloned(),
                                    })
                                } else if let Some(result) = value.get("result") {
                                    Ok(result.clone())
                                } else {
                                    Err(CdpError::InvalidResponse(
                                        "reply lacks result/error".into(),
                                    ))
                                };
                                let _ = request.reply.send(result);
                            }
                        } else if value.get("method").is_some() {
                            match serde_json::from_value::<CdpEvent>(value) {
                                Ok(event) => {
                                    let _ = reader_state.events.send(event);
                                }
                                Err(_) => {
                                    break CdpError::InvalidResponse("malformed event".into());
                                }
                            }
                        } else {
                            break CdpError::InvalidResponse(
                                "message lacks request ID or event method".into(),
                            );
                        }
                    }
                    Message::Ping(payload) => {
                        if pong_sender.try_send(Message::Pong(payload)).is_err() {
                            break CdpError::Transport(
                                "outgoing queue saturated while replying to ping".into(),
                            );
                        }
                    }
                    Message::Binary(_) => {
                        break CdpError::InvalidResponse("CDP requires text frames".into());
                    }
                    Message::Pong(_) | Message::Frame(_) | Message::Close(_) => {}
                }
            };
            reader_state.fail_all(failure);
            let _ = reader_stop.send(true);
        });

        Ok(Self {
            handle: Arc::new(Handle {
                state,
                outbound,
                shutdown,
                tasks: vec![writer_task.abort_handle(), reader_task.abort_handle()],
                next_id: AtomicU64::new(1),
                in_flight: Arc::new(Semaphore::new(options.in_flight_capacity)),
                options,
                license_guard: Mutex::new(None),
            }),
        })
    }

    pub fn is_closed(&self) -> bool {
        self.handle.state.closed.load(Ordering::Acquire)
    }

    pub fn set_license_guard(&self, guard: crate::engine::LicenseGuard) {
        *self
            .handle
            .license_guard
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(guard);
    }

    fn check_license(&self) -> Result<()> {
        if let Some(denial) = self
            .handle
            .license_guard
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .and_then(crate::engine::LicenseGuard::denial)
        {
            return Err(denial.into());
        }
        Ok(())
    }

    pub fn pending_count(&self) -> usize {
        self.handle
            .state
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn command_timeout(&self) -> Duration {
        self.handle.options.command_timeout
    }

    pub fn subscribe(&self) -> EventStream {
        EventStream {
            receiver: self.handle.state.events.subscribe(),
            shutdown: self.handle.shutdown.subscribe(),
        }
    }

    /// Await transport termination without consuming or polling the event bus.
    pub async fn wait_closed(&self) {
        let mut shutdown = self.handle.shutdown.subscribe();
        if !self.is_closed() && !*shutdown.borrow() {
            let _ = shutdown.changed().await;
        }
    }

    pub async fn execute(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value> {
        self.execute_with_timeout(
            method,
            params,
            session_id,
            self.handle.options.command_timeout,
        )
        .await
    }

    pub async fn execute_typed<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<T> {
        serde_json::from_value(self.execute(method, params, session_id).await?)
            .map_err(|e| CdpError::InvalidResponse(e.to_string()))
    }

    pub async fn execute_with_timeout(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        deadline: Duration,
    ) -> Result<Value> {
        let cleanup = matches!(
            method,
            "Browser.close"
                | "Target.closeTarget"
                | "Target.disposeBrowserContext"
                | "Target.detachFromTarget"
                | "Runtime.releaseObject"
                | "Runtime.releaseObjectGroup"
                | "Runtime.runIfWaitingForDebugger"
        ) || (method == "Target.setAutoAttach"
            && params.get("autoAttach") == Some(&Value::Bool(false)));
        if !cleanup {
            self.check_license()?;
        }
        let result = self
            .execute_unchecked(method, params, session_id, deadline)
            .await;
        if !cleanup {
            self.check_license()?;
        }
        result
    }

    async fn execute_unchecked(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        deadline: Duration,
    ) -> Result<Value> {
        if method.is_empty() || !params.is_object() || deadline.is_zero() {
            return Err(CdpError::Configuration(
                "method must be nonempty, params an object, and timeout positive".into(),
            ));
        }
        if self.is_closed() {
            return Err(CdpError::Closed);
        }
        let end = tokio::time::Instant::now()
            .checked_add(deadline)
            .ok_or_else(|| {
                CdpError::Configuration("command timeout overflows monotonic clock".into())
            })?;
        let _permit = tokio::time::timeout_at(end, self.handle.in_flight.clone().acquire_owned())
            .await
            .map_err(|_| CdpError::Timeout {
                method: method.to_owned(),
                timeout_ms: duration_ms(deadline),
            })?
            .map_err(|_| CdpError::Closed)?;
        if self.is_closed() {
            return Err(CdpError::Closed);
        }
        let id = self.handle.next_id.fetch_add(1, Ordering::Relaxed);
        if id == u64::MAX {
            self.close();
            return Err(CdpError::Configuration("request ID space exhausted".into()));
        }
        let (reply, receiver) = oneshot::channel();
        let guard = RequestGuard {
            state: self.handle.state.clone(),
            id,
        };
        self.handle
            .state
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                Pending {
                    method: method.to_owned(),
                    reply,
                },
            );
        // A connection failure between the first check and insertion must not
        // strand the new request until its deadline.
        if self.is_closed() {
            return Err(CdpError::Closed);
        }
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session_id {
            message["sessionId"] = json!(session);
        }
        let result = tokio::time::timeout_at(end, async {
            self.handle
                .outbound
                .send(Message::Text(message.to_string().into()))
                .await
                .map_err(|_| CdpError::Closed)?;
            receiver.await.map_err(|_| CdpError::Closed)?
        })
        .await
        .map_err(|_| CdpError::Timeout {
            method: method.to_owned(),
            timeout_ms: duration_ms(deadline),
        })?;
        drop(guard);
        result
    }

    /// Disconnect this shared transport. Browser process shutdown is a distinct
    /// operation (`Browser.close`); disconnecting never kills an attached host.
    pub fn close(&self) {
        self.handle.in_flight.close();
        self.handle.state.fail_all(CdpError::Closed);
        let _ = self.handle.shutdown.send(true);
    }
}

pub struct EventStream {
    receiver: broadcast::Receiver<CdpEvent>,
    shutdown: watch::Receiver<bool>,
}

impl EventStream {
    pub fn try_recv(&mut self) -> Result<Option<CdpEvent>> {
        if *self.shutdown.borrow() {
            return Err(CdpError::Closed);
        }
        match self.receiver.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(broadcast::error::TryRecvError::Empty) => Ok(None),
            Err(broadcast::error::TryRecvError::Closed) => Err(CdpError::Closed),
            Err(broadcast::error::TryRecvError::Lagged(count)) => Err(CdpError::EventLagged(count)),
        }
    }
    pub async fn recv(&mut self) -> Result<CdpEvent> {
        if *self.shutdown.borrow() {
            return Err(CdpError::Closed);
        }
        tokio::select! {
            biased;
            _ = self.shutdown.changed() => Err(CdpError::Closed),
            event = self.receiver.recv() => match event {
                Ok(event) => Ok(event),
                Err(broadcast::error::RecvError::Closed) => Err(CdpError::Closed),
                Err(broadcast::error::RecvError::Lagged(count)) => Err(CdpError::EventLagged(count)),
            },
        }
    }

    pub async fn wait_for(
        &mut self,
        method: &str,
        session_id: Option<&str>,
        deadline: Duration,
    ) -> Result<CdpEvent> {
        tokio::time::timeout(deadline, async {
            loop {
                let event = self.recv().await?;
                if event.method == method && event.session_id.as_deref() == session_id {
                    return Ok(event);
                }
            }
        })
        .await
        .map_err(|_| CdpError::Timeout {
            method: format!("event:{method}"),
            timeout_ms: duration_ms(deadline),
        })?
    }
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
