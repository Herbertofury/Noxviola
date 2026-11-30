//! Per-browser loopback proxy transport. With this Rust gateway, upstream
//! credentials do not appear in the browser command line. The selected Cloak
//! engine can instead use its own normalized native proxy argument. Destination
//! DNS is resolved by this gateway's upstream proxy, and its connections fail
//! closed when that proxy is unavailable.

use crate::config::{ConfigError, ProxyConfig};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, RootCertStore, pki_types::ServerName},
};
use url::Url;

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("invalid proxy bridge resource limits")]
    Limits,
    #[error("could not bind the loopback proxy listener: {0}")]
    Bind(#[source] std::io::Error),
}

/// Bounds are explicit and independently configurable; body streams have no size
/// cap. A live transfer resets its inactivity deadline on progress in either direction.
#[derive(Clone)]
pub struct ProxyBridgeOptions {
    pub handshake_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_header_bytes: usize,
    pub max_connections: usize,
    /// Supply a reviewed enterprise trust configuration when an HTTPS upstream
    /// uses a private CA. Default trust is the WebPKI root store, with verification.
    pub upstream_tls: Option<Arc<ClientConfig>>,
}

impl Default for ProxyBridgeOptions {
    fn default() -> Self {
        Self {
            handshake_timeout: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(300),
            max_header_bytes: 64 * 1024,
            max_connections: 256,
            upstream_tls: None,
        }
    }
}

impl fmt::Debug for ProxyBridgeOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyBridgeOptions")
            .field("handshake_timeout", &self.handshake_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("max_header_bytes", &self.max_header_bytes)
            .field("max_connections", &self.max_connections)
            .field("custom_trust", &self.upstream_tls.is_some())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct ProxyStats {
    pub accepted: u64,
    pub completed: u64,
    pub failed: u64,
    pub client_bytes: u64,
    pub upstream_bytes: u64,
}

#[derive(Default)]
struct Counters {
    accepted: AtomicU64,
    completed: AtomicU64,
    failed: AtomicU64,
    client_bytes: AtomicU64,
    upstream_bytes: AtomicU64,
}

/// Drop stops this bridge and all of its connections. `close().await` additionally
/// waits for listener/task cleanup; no timer or background polling is used.
pub struct ProxyBridge {
    address: SocketAddr,
    stop: watch::Sender<bool>,
    worker: Option<JoinHandle<()>>,
    counters: Arc<Counters>,
}

impl fmt::Debug for ProxyBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyBridge")
            .field("address", &self.address)
            .field("stats", &self.stats())
            .finish()
    }
}

impl ProxyBridge {
    pub async fn start(config: ProxyConfig) -> Result<Self, ProxyError> {
        Self::start_with_options(config, ProxyBridgeOptions::default()).await
    }

    pub async fn start_with_options(
        config: ProxyConfig,
        options: ProxyBridgeOptions,
    ) -> Result<Self, ProxyError> {
        let config = config.normalized()?;
        if options.handshake_timeout.is_zero()
            || options.idle_timeout.is_zero()
            || options.max_header_bytes < 1024
            || options.max_header_bytes > 1024 * 1024
            || options.max_connections == 0
        {
            return Err(ProxyError::Limits);
        }
        let upstream = Upstream::new(config, &options)?;
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(ProxyError::Bind)?;
        let address = listener.local_addr().map_err(ProxyError::Bind)?;
        let (stop, mut stopping) = watch::channel(false);
        let options = Arc::new(options);
        let upstream = Arc::new(upstream);
        let counters = Arc::new(Counters::default());
        let worker_counters = Arc::clone(&counters);
        let worker = tokio::spawn(async move {
            let mut sessions = JoinSet::new();
            loop {
                tokio::select! {
                    _ = stopping.changed() => break,
                    accepted = listener.accept(), if sessions.len() < options.max_connections => {
                        match accepted {
                            Ok((client, _)) => {
                                worker_counters.accepted.fetch_add(1, Ordering::Relaxed);
                                let upstream = Arc::clone(&upstream);
                                let options = Arc::clone(&options);
                                let counters = Arc::clone(&worker_counters);
                                sessions.spawn(async move {
                                    if serve(client, &upstream, &options, &counters).await.is_ok() {
                                        counters.completed.fetch_add(1, Ordering::Relaxed);
                                    } else {
                                        counters.failed.fetch_add(1, Ordering::Relaxed);
                                    }
                                });
                            }
                            Err(_) => break,
                        }
                    }
                    _ = sessions.join_next(), if !sessions.is_empty() => {}
                }
            }
            sessions.abort_all();
            while sessions.join_next().await.is_some() {}
        });
        Ok(Self {
            address,
            stop,
            worker: Some(worker),
            counters,
        })
    }

    pub fn endpoint(&self) -> String {
        format!("http://{}", self.address)
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn stats(&self) -> ProxyStats {
        ProxyStats {
            accepted: self.counters.accepted.load(Ordering::Relaxed),
            completed: self.counters.completed.load(Ordering::Relaxed),
            failed: self.counters.failed.load(Ordering::Relaxed),
            client_bytes: self.counters.client_bytes.load(Ordering::Relaxed),
            upstream_bytes: self.counters.upstream_bytes.load(Ordering::Relaxed),
        }
    }

    pub async fn close(mut self) {
        let _ = self.stop.send(true);
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
    }
}

impl Drop for ProxyBridge {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

struct Upstream {
    host: String,
    port: u16,
    scheme: String,
    username: Option<String>,
    password: Option<String>,
    authorization: Option<String>,
    tls: Option<TlsConnector>,
}

impl Upstream {
    fn new(config: ProxyConfig, options: &ProxyBridgeOptions) -> Result<Self, ProxyError> {
        let parsed = Url::parse(&config.server)
            .map_err(|_| ConfigError::Proxy("malformed normalized endpoint"))?;
        let host = parsed
            .host_str()
            .ok_or(ConfigError::Proxy("missing upstream hostname"))?
            .trim_matches(['[', ']'])
            .to_owned();
        let port = parsed.port_or_known_default().unwrap_or(1080);
        let tls = if parsed.scheme() == "https" {
            crate::init_tls();
            let client_config = options.upstream_tls.clone().unwrap_or_else(|| {
                let roots = RootCertStore {
                    roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
                };
                Arc::new(
                    ClientConfig::builder()
                        .with_root_certificates(roots)
                        .with_no_client_auth(),
                )
            });
            Some(TlsConnector::from(client_config))
        } else {
            None
        };
        if config.is_socks()
            && config.has_credentials()
            && (config.username.as_deref().unwrap_or_default().is_empty()
                || config.username.as_deref().unwrap_or_default().len() > 255
                || config.password.as_deref().unwrap_or_default().len() > 255)
        {
            return Err(ConfigError::Proxy(
                "SOCKS5 credentials require a 1..255 byte username and at most 255 password bytes",
            )
            .into());
        }
        let authorization = config.has_credentials().then(|| {
            STANDARD.encode(format!(
                "{}:{}",
                config.username.as_deref().unwrap_or_default(),
                config.password.as_deref().unwrap_or_default()
            ))
        });
        Ok(Self {
            host,
            port,
            scheme: parsed.scheme().to_owned(),
            username: config.username,
            password: config.password,
            authorization,
            tls,
        })
    }

    async fn connect(&self) -> Result<BoxStream, FlowError> {
        let tcp = TcpStream::connect((self.host.as_str(), self.port))
            .await
            .map_err(|_| FlowError::Upstream)?;
        let _ = tcp.set_nodelay(true);
        if let Some(tls) = &self.tls {
            let name = ServerName::try_from(self.host.clone()).map_err(|_| FlowError::Upstream)?;
            let stream = tls.connect(name, tcp).await.map_err(|_| FlowError::Tls)?;
            Ok(Box::new(stream))
        } else {
            Ok(Box::new(tcp))
        }
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
type BoxStream = Box<dyn Stream>;

#[derive(Debug)]
enum FlowError {
    Client,
    Upstream,
    Tls,
    Timeout,
    Header,
    UpstreamRefused,
}

impl FlowError {
    fn body(&self) -> &'static str {
        match self {
            Self::Client | Self::Header => "Malformed or oversized proxy request.\n",
            Self::Upstream => {
                "Configured upstream proxy is unavailable. No direct connection was attempted.\n"
            }
            Self::Tls => {
                "Configured HTTPS proxy failed certificate verification or TLS negotiation.\n"
            }
            Self::Timeout => "Proxy handshake or stream timed out.\n",
            Self::UpstreamRefused => {
                "Configured upstream proxy refused the connection or authentication.\n"
            }
        }
    }
}

struct Request {
    method: String,
    version: String,
    absolute_url: Option<Url>,
    host: String,
    port: u16,
    authority: String,
    headers: Vec<(String, Vec<u8>)>,
    tail: Vec<u8>,
    upgrade: bool,
}

async fn serve(
    mut client: TcpStream,
    upstream: &Upstream,
    options: &ProxyBridgeOptions,
    counters: &Counters,
) -> Result<(), FlowError> {
    let _ = client.set_nodelay(true);
    let handshake = timeout(
        options.handshake_timeout,
        prepare_upstream(&mut client, upstream, options),
    )
    .await;
    let (mut remote, request, remote_tail) = match handshake {
        Ok(Ok(result)) => result,
        failure => {
            let failure = match failure {
                Ok(Err(error)) => error,
                _ => FlowError::Timeout,
            };
            let code = if matches!(failure, FlowError::Client | FlowError::Header) {
                "400 Bad Request"
            } else {
                "502 Bad Gateway"
            };
            let body = failure.body();
            let response = format!(
                "HTTP/1.1 {code}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = timeout(
                options.handshake_timeout,
                client.write_all(response.as_bytes()),
            )
            .await;
            return Err(failure);
        }
    };
    if request.method == "CONNECT" {
        timeout(
            options.handshake_timeout,
            client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n"),
        )
        .await
        .map_err(|_| FlowError::Timeout)?
        .map_err(|_| FlowError::Client)?;
    }
    if !remote_tail.is_empty() {
        timeout(options.handshake_timeout, client.write_all(&remote_tail))
            .await
            .map_err(|_| FlowError::Timeout)?
            .map_err(|_| FlowError::Client)?;
        counters
            .upstream_bytes
            .fetch_add(remote_tail.len() as u64, Ordering::Relaxed);
    }
    if !request.tail.is_empty() {
        timeout(options.handshake_timeout, remote.write_all(&request.tail))
            .await
            .map_err(|_| FlowError::Timeout)?
            .map_err(|_| FlowError::Upstream)?;
        counters
            .client_bytes
            .fetch_add(request.tail.len() as u64, Ordering::Relaxed);
    }
    relay(&mut client, &mut remote, options.idle_timeout, counters).await
}

async fn prepare_upstream(
    client: &mut TcpStream,
    upstream: &Upstream,
    options: &ProxyBridgeOptions,
) -> Result<(BoxStream, Request, Vec<u8>), FlowError> {
    let (headers, tail) = read_headers(client, options.max_header_bytes).await?;
    let request = parse_request(&headers, tail)?;
    let mut remote = upstream.connect().await?;
    let mut remote_tail = Vec::new();
    if upstream.scheme.starts_with("socks5") {
        socks_handshake(&mut remote, upstream, &request).await?;
        if request.method != "CONNECT" {
            remote
                .write_all(&rewrite_request(&request, false, None)?)
                .await
                .map_err(|_| FlowError::Upstream)?;
        }
    } else if request.method == "CONNECT" {
        let mut connect = format!(
            "CONNECT {} HTTP/1.1\r\nHost: {}\r\n",
            request.authority, request.authority
        );
        if let Some(authorization) = &upstream.authorization {
            connect.push_str(&format!("Proxy-Authorization: Basic {authorization}\r\n"));
        }
        connect.push_str("Proxy-Connection: keep-alive\r\n\r\n");
        remote
            .write_all(connect.as_bytes())
            .await
            .map_err(|_| FlowError::Upstream)?;
        let (response, tail) = read_headers(&mut remote, options.max_header_bytes)
            .await
            .map_err(|_| FlowError::UpstreamRefused)?;
        let status_line = response
            .split(|byte| *byte == b'\n')
            .next()
            .ok_or(FlowError::UpstreamRefused)?;
        let status_line =
            std::str::from_utf8(status_line).map_err(|_| FlowError::UpstreamRefused)?;
        let mut parts = status_line.split_ascii_whitespace();
        if !matches!(parts.next(), Some("HTTP/1.0" | "HTTP/1.1")) {
            return Err(FlowError::UpstreamRefused);
        }
        let status: u16 = parts
            .next()
            .ok_or(FlowError::UpstreamRefused)?
            .parse()
            .map_err(|_| FlowError::UpstreamRefused)?;
        if !(200..300).contains(&status) {
            return Err(FlowError::UpstreamRefused);
        }
        remote_tail = tail;
    } else {
        remote
            .write_all(&rewrite_request(
                &request,
                true,
                upstream.authorization.as_deref(),
            )?)
            .await
            .map_err(|_| FlowError::Upstream)?;
    }
    Ok((remote, request, remote_tail))
}

async fn read_headers(
    stream: &mut (impl AsyncRead + Unpin + ?Sized),
    maximum: usize,
) -> Result<(Vec<u8>, Vec<u8>), FlowError> {
    let mut buffer = Vec::with_capacity(maximum.min(4096));
    let mut chunk = [0; 4096];
    let mut searched = 0;
    loop {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|_| FlowError::Client)?;
        if read == 0 {
            return Err(FlowError::Header);
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(index) = buffer[searched..]
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
        {
            let end = searched + index + 4;
            if end > maximum {
                return Err(FlowError::Header);
            }
            let tail = buffer.split_off(end);
            return Ok((buffer, tail));
        }
        if buffer.len() >= maximum {
            return Err(FlowError::Header);
        }
        searched = buffer.len().saturating_sub(3);
    }
}

fn parse_request(bytes: &[u8], tail: Vec<u8>) -> Result<Request, FlowError> {
    let header_body = bytes.strip_suffix(b"\r\n\r\n").ok_or(FlowError::Header)?;
    let lines: Vec<_> = header_body.split(|byte| *byte == b'\n').collect();
    let mut lines = lines.iter().enumerate().map(|(index, line)| {
        if index + 1 < lines.len() {
            line.strip_suffix(b"\r").ok_or(FlowError::Header)
        } else {
            Ok(*line)
        }
    });
    let first = lines.next().ok_or(FlowError::Header)??;
    let first = std::str::from_utf8(first).map_err(|_| FlowError::Header)?;
    let parts: Vec<_> = first.split(' ').collect();
    if parts.len() != 3
        || parts[0].is_empty()
        || !parts[0].bytes().all(|byte| byte.is_ascii_uppercase())
        || !["HTTP/1.0", "HTTP/1.1"].contains(&parts[2])
    {
        return Err(FlowError::Header);
    }
    let method = parts[0].to_owned();
    let mut headers = Vec::new();
    let mut content_length = None;
    let mut transfer_encoding = None;
    for line in lines {
        let line = line?;
        let colon = line
            .iter()
            .position(|byte| *byte == b':')
            .ok_or(FlowError::Header)?;
        let name = &line[..colon];
        if name.is_empty() || !name.iter().copied().all(header_token) {
            return Err(FlowError::Header);
        }
        let name = String::from_utf8(name.to_vec()).map_err(|_| FlowError::Header)?;
        let value = trim_spaces(&line[colon + 1..]);
        if value
            .iter()
            .any(|byte| *byte < b' ' && *byte != b'\t' || *byte == 127)
        {
            return Err(FlowError::Header);
        }
        if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() || value.is_empty() || !value.iter().all(u8::is_ascii_digit)
            {
                return Err(FlowError::Header);
            }
            content_length = Some(
                std::str::from_utf8(value)
                    .map_err(|_| FlowError::Header)?
                    .parse::<u64>()
                    .map_err(|_| FlowError::Header)?,
            );
        }
        if name.eq_ignore_ascii_case("transfer-encoding") {
            if transfer_encoding.is_some() || !value.eq_ignore_ascii_case(b"chunked") {
                return Err(FlowError::Header);
            }
            transfer_encoding = Some(());
        }
        headers.push((name, value.to_vec()));
    }
    if content_length.is_some() && transfer_encoding.is_some() {
        return Err(FlowError::Header);
    }
    let connection_tokens: Vec<_> = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("connection"))
        .flat_map(|(_, value)| value.split(|byte| *byte == b',').map(trim_spaces))
        .collect();
    // Stripping hop-by-hop nominated framing headers while forwarding a body
    // would turn it into a second request at the next parser.
    if connection_tokens.iter().any(|token| {
        token.eq_ignore_ascii_case(b"content-length")
            || token.eq_ignore_ascii_case(b"transfer-encoding")
    }) {
        return Err(FlowError::Header);
    }
    let upgrades: Vec<_> = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("upgrade"))
        .collect();
    let upgrade = connection_tokens
        .iter()
        .any(|token| token.eq_ignore_ascii_case(b"upgrade"));
    if upgrade == upgrades.is_empty()
        || upgrades.len() > 1
        || upgrade && (method != "GET" || parts[2] != "HTTP/1.1" || upgrades[0].1.is_empty())
    {
        return Err(FlowError::Header);
    }
    let (absolute_url, host, port, authority) = if method == "CONNECT" {
        if parts[1].contains(['/', '\\', '?', '#', '@']) {
            return Err(FlowError::Header);
        }
        let target = Url::parse(&format!("https://{}", parts[1])).map_err(|_| FlowError::Header)?;
        if target.host_str().is_none()
            || !target.username().is_empty()
            || target.password().is_some()
            || target.path() != "/"
            || target.query().is_some()
            || target.fragment().is_some()
        {
            return Err(FlowError::Header);
        }
        let host = target
            .host_str()
            .unwrap()
            .trim_matches(['[', ']'])
            .to_owned();
        let port = target.port_or_known_default().ok_or(FlowError::Header)?;
        let authority = authority(&host, port);
        (None, host, port, authority)
    } else {
        let url = Url::parse(parts[1]).map_err(|_| FlowError::Header)?;
        if url.scheme() != "http"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(FlowError::Header);
        }
        let host = url.host_str().unwrap().trim_matches(['[', ']']).to_owned();
        let port = url.port_or_known_default().ok_or(FlowError::Header)?;
        let authority = authority(&host, port);
        (Some(url), host, port, authority)
    };
    if port == 0 {
        return Err(FlowError::Header);
    }
    Ok(Request {
        method,
        version: parts[2].to_owned(),
        absolute_url,
        host,
        port,
        authority,
        headers,
        tail,
        upgrade,
    })
}

fn header_token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

fn trim_spaces(mut bytes: &[u8]) -> &[u8] {
    while bytes
        .first()
        .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
    {
        bytes = &bytes[1..];
    }
    while bytes
        .last()
        .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
    {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn rewrite_request(
    request: &Request,
    absolute_form: bool,
    authorization: Option<&str>,
) -> Result<Vec<u8>, FlowError> {
    let url = request.absolute_url.as_ref().ok_or(FlowError::Header)?;
    let target = if absolute_form {
        url.as_str().to_owned()
    } else {
        format!(
            "{}{}",
            url.path(),
            url.query()
                .map_or_else(String::new, |query| format!("?{query}"))
        )
    };
    let mut bytes = format!(
        "{} {target} {}\r\nHost: {}\r\n",
        request.method, request.version, request.authority
    )
    .into_bytes();
    let connection_tokens: Vec<_> = request
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("connection"))
        .flat_map(|(_, value)| value.split(|byte| *byte == b',').map(trim_spaces))
        .collect();
    for (name, value) in &request.headers {
        if [
            "host",
            "proxy-authorization",
            "proxy-connection",
            "connection",
            "keep-alive",
        ]
        .iter()
        .any(|skip| name.eq_ignore_ascii_case(skip))
            || (connection_tokens
                .iter()
                .any(|token| token.eq_ignore_ascii_case(name.as_bytes()))
                && !(request.upgrade && name.eq_ignore_ascii_case("upgrade")))
        {
            continue;
        }
        bytes.extend_from_slice(name.as_bytes());
        bytes.extend_from_slice(b": ");
        bytes.extend_from_slice(value);
        bytes.extend_from_slice(b"\r\n");
    }
    if let Some(authorization) = authorization {
        bytes.extend_from_slice(
            format!("Proxy-Authorization: Basic {authorization}\r\n").as_bytes(),
        );
    }
    // One absolute-form transaction per connection means proxy credentials are
    // injected for every request, including browsers using connection reuse.
    if request.upgrade {
        bytes.extend_from_slice(b"Connection: Upgrade\r\n\r\n");
    } else {
        bytes.extend_from_slice(b"Connection: close\r\n");
        if absolute_form {
            bytes.extend_from_slice(b"Proxy-Connection: close\r\n");
        }
        bytes.extend_from_slice(b"\r\n");
    }
    Ok(bytes)
}

async fn socks_handshake(
    remote: &mut BoxStream,
    upstream: &Upstream,
    request: &Request,
) -> Result<(), FlowError> {
    let authenticated = upstream.username.is_some() || upstream.password.is_some();
    remote
        .write_all(&[5, 1, if authenticated { 2 } else { 0 }])
        .await
        .map_err(|_| FlowError::Upstream)?;
    let mut response = [0; 2];
    remote
        .read_exact(&mut response)
        .await
        .map_err(|_| FlowError::Upstream)?;
    if response != [5, if authenticated { 2 } else { 0 }] {
        return Err(FlowError::UpstreamRefused);
    }
    if authenticated {
        let username = upstream.username.as_deref().unwrap_or_default().as_bytes();
        let password = upstream.password.as_deref().unwrap_or_default().as_bytes();
        let mut credentials = Vec::with_capacity(username.len() + password.len() + 3);
        credentials.extend_from_slice(&[1, username.len() as u8]);
        credentials.extend_from_slice(username);
        credentials.push(password.len() as u8);
        credentials.extend_from_slice(password);
        remote
            .write_all(&credentials)
            .await
            .map_err(|_| FlowError::Upstream)?;
        remote
            .read_exact(&mut response)
            .await
            .map_err(|_| FlowError::Upstream)?;
        if response != [1, 0] {
            return Err(FlowError::UpstreamRefused);
        }
    }
    let mut connect = vec![5, 1, 0];
    match request.host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            connect.push(1);
            connect.extend_from_slice(&ip.octets());
        }
        Ok(IpAddr::V6(ip)) => {
            connect.push(4);
            connect.extend_from_slice(&ip.octets());
        }
        Err(_) => {
            if request.host.is_empty() || request.host.len() > 255 {
                return Err(FlowError::Header);
            }
            connect.extend_from_slice(&[3, request.host.len() as u8]);
            connect.extend_from_slice(request.host.as_bytes());
        }
    }
    connect.extend_from_slice(&request.port.to_be_bytes());
    remote
        .write_all(&connect)
        .await
        .map_err(|_| FlowError::Upstream)?;
    let mut reply = [0; 4];
    remote
        .read_exact(&mut reply)
        .await
        .map_err(|_| FlowError::Upstream)?;
    if reply[..3] != [5, 0, 0] {
        return Err(FlowError::UpstreamRefused);
    }
    let bytes = match reply[3] {
        1 => 4,
        4 => 16,
        3 => remote.read_u8().await.map_err(|_| FlowError::Upstream)? as usize,
        _ => return Err(FlowError::UpstreamRefused),
    };
    let mut bound_address = vec![0; bytes + 2];
    remote
        .read_exact(&mut bound_address)
        .await
        .map_err(|_| FlowError::Upstream)?;
    Ok(())
}

async fn relay(
    client: &mut TcpStream,
    upstream: &mut BoxStream,
    idle: Duration,
    counters: &Counters,
) -> Result<(), FlowError> {
    let (mut client_read, mut client_write) = tokio::io::split(client);
    let (mut upstream_read, mut upstream_write) = tokio::io::split(upstream);
    let mut client_open = true;
    let mut upstream_open = true;
    let mut client_buffer = vec![0; 32 * 1024];
    let mut upstream_buffer = vec![0; 32 * 1024];
    while client_open || upstream_open {
        enum Progress {
            Client(std::io::Result<usize>),
            Upstream(std::io::Result<usize>),
        }
        let next = timeout(idle, async {
            tokio::select! {
                read = client_read.read(&mut client_buffer), if client_open => Progress::Client(read),
                read = upstream_read.read(&mut upstream_buffer), if upstream_open => Progress::Upstream(read),
            }
        }).await.map_err(|_| FlowError::Timeout)?;
        match next {
            Progress::Client(Ok(0)) => {
                client_open = false;
                timeout(idle, upstream_write.shutdown())
                    .await
                    .map_err(|_| FlowError::Timeout)?
                    .map_err(|_| FlowError::Upstream)?;
            }
            Progress::Upstream(Ok(0)) => {
                upstream_open = false;
                timeout(idle, client_write.shutdown())
                    .await
                    .map_err(|_| FlowError::Timeout)?
                    .map_err(|_| FlowError::Client)?;
            }
            Progress::Client(Ok(read)) => {
                timeout(idle, upstream_write.write_all(&client_buffer[..read]))
                    .await
                    .map_err(|_| FlowError::Timeout)?
                    .map_err(|_| FlowError::Upstream)?;
                counters
                    .client_bytes
                    .fetch_add(read as u64, Ordering::Relaxed);
            }
            Progress::Upstream(Ok(read)) => {
                timeout(idle, client_write.write_all(&upstream_buffer[..read]))
                    .await
                    .map_err(|_| FlowError::Timeout)?
                    .map_err(|_| FlowError::Client)?;
                counters
                    .upstream_bytes
                    .fetch_add(read as u64, Ordering::Relaxed);
            }
            Progress::Client(Err(_)) => return Err(FlowError::Client),
            Progress::Upstream(Err(_)) => return Err(FlowError::Upstream),
        }
    }
    Ok(())
}
