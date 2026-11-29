use base64::{Engine, engine::general_purpose::STANDARD};
use noxviola_cloak::{
    config::ProxyConfig,
    proxy::{ProxyBridge, ProxyBridgeOptions},
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{ClientConfig, RootCertStore, ServerConfig, pki_types::PrivatePkcs8KeyDer},
};

const DEADLINE: Duration = Duration::from_secs(5);

async fn headers(stream: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
    timeout(DEADLINE, async {
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            bytes.push(stream.read_u8().await.unwrap());
            assert!(bytes.len() < 100_000);
        }
        bytes
    })
    .await
    .expect("header deadline")
}

async fn exchange(bridge: &ProxyBridge, request: &[u8]) -> Vec<u8> {
    timeout(DEADLINE, async {
        let mut socket = TcpStream::connect(bridge.address()).await.unwrap();
        socket.write_all(request).await.unwrap();
        socket.shutdown().await.unwrap();
        let mut response = Vec::new();
        socket.read_to_end(&mut response).await.unwrap();
        response
    })
    .await
    .expect("exchange deadline")
}

async fn listener() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    (listener, address)
}

#[tokio::test]
async fn http_auth_is_forwarded_only_to_the_upstream_and_body_is_preserved() {
    let (upstream, address) = listener().await;
    let worker = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let request = headers(&mut socket).await;
        let text = String::from_utf8(request).unwrap();
        assert!(text.starts_with("POST http://does-not-resolve.invalid/upload?q=1 HTTP/1.1\r\n"));
        assert!(text.contains(&format!(
            "Proxy-Authorization: Basic {}\r\n",
            STANDARD.encode("user@domain:password+=:/")
        )));
        assert!(!text.contains("BrowserSecret"));
        assert!(text.contains("Authorization: Bearer origin-token\r\n"));
        assert!(text.contains("Host: does-not-resolve.invalid:80\r\n"));
        let mut body = vec![0; 12];
        socket.read_exact(&mut body).await.unwrap();
        assert_eq!(&body, b"hello\0world!");
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello")
            .await
            .unwrap();
        socket.shutdown().await.unwrap();
    });
    let proxy = ProxyConfig::from_parts(
        &format!("http://{address}"),
        Some("user@domain".into()),
        Some("password+=:/".into()),
        "",
    )
    .unwrap();
    let bridge = ProxyBridge::start(proxy).await.unwrap();
    assert!(bridge.address().ip().is_loopback());
    let response = exchange(&bridge, b"POST http://does-not-resolve.invalid/upload?q=1 HTTP/1.1\r\nHost: replaced.invalid\r\nContent-Length: 12\r\nProxy-Authorization: Basic BrowserSecret\r\nAuthorization: Bearer origin-token\r\n\r\nhello\0world!").await;
    assert!(response.ends_with(b"hello"));
    worker.await.unwrap();
    bridge.close().await;
}

#[tokio::test]
async fn connect_preserves_buffered_bytes_and_bidirectional_half_close() {
    let (upstream, address) = listener().await;
    let worker = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let request = String::from_utf8(headers(&mut socket).await).unwrap();
        assert!(request.starts_with("CONNECT never-resolve.invalid:443 HTTP/1.1\r\n"));
        socket
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\ninitial-upstream")
            .await
            .unwrap();
        let mut payload = Vec::new();
        socket.read_to_end(&mut payload).await.unwrap();
        assert_eq!(payload, b"initial-clientlater-client");
        socket.write_all(&payload).await.unwrap();
        socket.shutdown().await.unwrap();
    });
    let bridge = ProxyBridge::start(ProxyConfig::parse(&format!("http://{address}")).unwrap())
        .await
        .unwrap();
    let mut client = TcpStream::connect(bridge.address()).await.unwrap();
    client.write_all(b"CONNECT never-resolve.invalid:443 HTTP/1.1\r\nHost: never-resolve.invalid:443\r\n\r\ninitial-client").await.unwrap();
    assert_eq!(
        headers(&mut client).await,
        b"HTTP/1.1 200 Connection Established\r\n\r\n"
    );
    client.write_all(b"later-client").await.unwrap();
    client.shutdown().await.unwrap();
    let mut bytes = Vec::new();
    timeout(DEADLINE, client.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bytes, b"initial-upstreaminitial-clientlater-client");
    worker.await.unwrap();
    bridge.close().await;
}

async fn socks_accept(
    socket: &mut (impl AsyncRead + AsyncWrite + Unpin),
    credentials: Option<(&str, &str)>,
) -> (String, u16) {
    let mut greeting = [0; 3];
    socket.read_exact(&mut greeting).await.unwrap();
    assert_eq!(greeting, [5, 1, if credentials.is_some() { 2 } else { 0 }]);
    socket.write_all(&[5, greeting[2]]).await.unwrap();
    if let Some((username, password)) = credentials {
        assert_eq!(socket.read_u8().await.unwrap(), 1);
        let username_length = socket.read_u8().await.unwrap() as usize;
        let mut received = vec![0; username_length];
        socket.read_exact(&mut received).await.unwrap();
        assert_eq!(received, username.as_bytes());
        let password_length = socket.read_u8().await.unwrap() as usize;
        received.resize(password_length, 0);
        socket.read_exact(&mut received).await.unwrap();
        assert_eq!(received, password.as_bytes());
        socket.write_all(&[1, 0]).await.unwrap();
    }
    let mut command = [0; 4];
    socket.read_exact(&mut command).await.unwrap();
    assert_eq!(&command[..3], &[5, 1, 0]);
    let host = match command[3] {
        3 => {
            let length = socket.read_u8().await.unwrap() as usize;
            let mut name = vec![0; length];
            socket.read_exact(&mut name).await.unwrap();
            String::from_utf8(name).unwrap()
        }
        1 => {
            let mut bytes = [0; 4];
            socket.read_exact(&mut bytes).await.unwrap();
            std::net::Ipv4Addr::from(bytes).to_string()
        }
        4 => {
            let mut bytes = [0; 16];
            socket.read_exact(&mut bytes).await.unwrap();
            std::net::Ipv6Addr::from(bytes).to_string()
        }
        _ => panic!("unknown address type"),
    };
    let port = socket.read_u16().await.unwrap();
    // Exercise domain-name response parsing, not just the IPv4 happy path.
    socket
        .write_all(&[5, 0, 0, 3, 5, b'b', b'o', b'u', b'n', b'd', 0, 0])
        .await
        .unwrap();
    (host, port)
}

#[tokio::test]
async fn socks_auth_and_remote_dns_work_without_resolving_destination_locally() {
    let (upstream, address) = listener().await;
    let worker = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let (host, port) = socks_accept(&mut socket, Some(("user@name", "pa+=:@ss"))).await;
        assert_eq!(host, "remote-only.invalid");
        assert_eq!(port, 443);
        let mut bytes = Vec::new();
        socket.read_to_end(&mut bytes).await.unwrap();
        socket.write_all(&bytes).await.unwrap();
        socket.shutdown().await.unwrap();
    });
    let bridge = ProxyBridge::start(
        ProxyConfig::parse(&format!("socks5://user%40name:pa%2B%3D%3A%40ss@{address}")).unwrap(),
    )
    .await
    .unwrap();
    let response = exchange(
        &bridge,
        b"CONNECT remote-only.invalid:443 HTTP/1.1\r\n\r\nopaque\0TLS\xffbytes",
    )
    .await;
    assert!(response.starts_with(b"HTTP/1.1 200"));
    assert!(response.ends_with(b"opaque\0TLS\xffbytes"));
    worker.await.unwrap();
    bridge.close().await;
}

#[tokio::test]
async fn socks_http_uses_origin_form_and_keeps_chunked_body_unchanged() {
    let (upstream, address) = listener().await;
    let worker = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let (host, port) = socks_accept(&mut socket, None).await;
        assert_eq!(host, "remote-only.invalid");
        assert_eq!(port, 8080);
        let request = String::from_utf8(headers(&mut socket).await).unwrap();
        assert!(request.starts_with("POST /upload?binary=1 HTTP/1.1\r\n"));
        assert!(request.contains("Transfer-Encoding: chunked\r\n"));
        assert!(!request.contains("Proxy-Authorization"));
        let mut body = Vec::new();
        socket.read_to_end(&mut body).await.unwrap();
        assert_eq!(body, b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n");
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
        socket.shutdown().await.unwrap();
    });
    let bridge = ProxyBridge::start(ProxyConfig::parse(&format!("socks5h://{address}")).unwrap())
        .await
        .unwrap();
    let response = exchange(&bridge, b"POST http://remote-only.invalid:8080/upload?binary=1 HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n").await;
    assert!(response.ends_with(b"ok"));
    worker.await.unwrap();
    bridge.close().await;
}

#[tokio::test]
async fn socks_connect_handles_ipv6_destination() {
    let (upstream, address) = listener().await;
    let worker = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let (host, port) = socks_accept(&mut socket, None).await;
        assert_eq!(host, "2001:db8::1234");
        assert_eq!(port, 8443);
        socket.shutdown().await.unwrap();
    });
    let bridge = ProxyBridge::start(ProxyConfig::parse(&format!("socks5://{address}")).unwrap())
        .await
        .unwrap();
    assert!(
        exchange(&bridge, b"CONNECT [2001:db8::1234]:8443 HTTP/1.1\r\n\r\n")
            .await
            .starts_with(b"HTTP/1.1 200")
    );
    worker.await.unwrap();
    bridge.close().await;
}

fn tls_fixture() -> (TlsAcceptor, Arc<ClientConfig>) {
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let issued = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let certificate = issued.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(issued.signing_key.serialize_der());
    let server = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![certificate.clone()], key.into())
        .unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(certificate).unwrap();
    let client = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (TlsAcceptor::from(Arc::new(server)), Arc::new(client))
}

#[tokio::test]
async fn https_proxy_uses_verified_tls_and_preserves_basic_auth() {
    let (upstream, address) = listener().await;
    let (tls, trust) = tls_fixture();
    let worker = tokio::spawn(async move {
        let (socket, _) = upstream.accept().await.unwrap();
        let mut socket = tls.accept(socket).await.unwrap();
        let request = String::from_utf8(headers(&mut socket).await).unwrap();
        assert!(request.starts_with("GET http://private-target.invalid/ HTTP/1.1\r\n"));
        assert!(request.contains(&format!(
            "Proxy-Authorization: Basic {}\r\n",
            STANDARD.encode("user:pass")
        )));
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecure")
            .await
            .unwrap();
        socket.shutdown().await.unwrap();
    });
    let config =
        ProxyConfig::parse(&format!("https://user:pass@localhost:{}", address.port())).unwrap();
    let bridge = ProxyBridge::start_with_options(
        config,
        ProxyBridgeOptions {
            upstream_tls: Some(trust),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        exchange(
            &bridge,
            b"GET http://private-target.invalid/ HTTP/1.1\r\n\r\n"
        )
        .await
        .ends_with(b"secure")
    );
    worker.await.unwrap();
    bridge.close().await;
}

#[tokio::test]
async fn https_proxy_certificate_hostname_mismatch_fails_closed() {
    let (upstream, address) = listener().await;
    let (tls, trust) = tls_fixture();
    let worker = tokio::spawn(async move {
        let (socket, _) = upstream.accept().await.unwrap();
        assert!(tls.accept(socket).await.is_err());
    });
    // Trusted certificate is for localhost, not 127.0.0.1.
    let config = ProxyConfig::parse(&format!("https://{address}")).unwrap();
    let bridge = ProxyBridge::start_with_options(
        config,
        ProxyBridgeOptions {
            upstream_tls: Some(trust),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let response = exchange(&bridge, b"CONNECT remote-only.invalid:443 HTTP/1.1\r\n\r\n").await;
    assert!(response.starts_with(b"HTTP/1.1 502"));
    assert!(
        String::from_utf8(response)
            .unwrap()
            .contains("certificate verification")
    );
    worker.await.unwrap();
    bridge.close().await;
}

#[tokio::test]
async fn upstream_refusal_is_sanitized_without_credentials_or_retry() {
    let (upstream, address) = listener().await;
    let worker = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let _ = headers(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 407 secret-upstream-response\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });
    let bridge = ProxyBridge::start(
        ProxyConfig::parse(&format!("http://user:synthetic-secret@{address}")).unwrap(),
    )
    .await
    .unwrap();
    let response = String::from_utf8(
        exchange(&bridge, b"CONNECT remote-only.invalid:443 HTTP/1.1\r\n\r\n").await,
    )
    .unwrap();
    assert!(response.starts_with("HTTP/1.1 502"));
    assert!(!response.contains("secret"));
    worker.await.unwrap();
    bridge.close().await;
}

#[tokio::test]
async fn unreachable_proxy_never_falls_back_to_a_direct_target_connection() {
    let (upstream, upstream_address) = listener().await;
    drop(upstream);
    let (destination, destination_address) = listener().await;
    let bridge =
        ProxyBridge::start(ProxyConfig::parse(&format!("http://{upstream_address}")).unwrap())
            .await
            .unwrap();
    let response = exchange(
        &bridge,
        format!("GET http://{destination_address}/ HTTP/1.1\r\n\r\n").as_bytes(),
    )
    .await;
    assert!(response.starts_with(b"HTTP/1.1 502"));
    assert!(
        timeout(Duration::from_millis(100), destination.accept())
            .await
            .is_err()
    );
    bridge.close().await;
}

#[tokio::test]
async fn malformed_and_smuggled_requests_are_rejected_before_upstream_connect() {
    let (upstream, address) = listener().await;
    let bridge = ProxyBridge::start(ProxyConfig::parse(&format!("http://{address}")).unwrap())
        .await
        .unwrap();
    for request in [
        "GET /relative HTTP/1.1\r\nHost: target\r\n\r\n",
        "GET http://target/ HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\nx",
        "GET http://target/ HTTP/1.1\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\nx",
        "POST http://target/ HTTP/1.1\r\nContent-Length: 1\r\nConnection: Content-Length\r\n\r\nx",
        "POST http://target/ HTTP/1.1\r\nTransfer-Encoding: chunked\r\nConnection: transfer-encoding\r\n\r\n0\r\n\r\n",
        "GET http://target/ HTTP/1.1\r\n folded: header\r\n\r\n",
        "GET http://user:secret@target/ HTTP/1.1\r\n\r\n",
    ] {
        assert!(
            exchange(&bridge, request.as_bytes())
                .await
                .starts_with(b"HTTP/1.1 400")
        );
    }
    assert!(
        timeout(Duration::from_millis(100), upstream.accept())
            .await
            .is_err()
    );
    bridge.close().await;
}

#[tokio::test]
async fn websocket_upgrade_headers_and_frames_survive_http_proxy_routing() {
    let (upstream, address) = listener().await;
    let worker = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let request = String::from_utf8(headers(&mut socket).await).unwrap();
        assert!(request.contains("Upgrade: websocket\r\n"));
        assert!(request.contains("Connection: Upgrade\r\n"));
        assert!(!request.contains("Connection: close\r\n"));
        socket.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n").await.unwrap();
        let mut frames = Vec::new();
        socket.read_to_end(&mut frames).await.unwrap();
        socket.write_all(&frames).await.unwrap();
        socket.shutdown().await.unwrap();
    });
    let bridge = ProxyBridge::start(ProxyConfig::parse(&format!("http://{address}")).unwrap())
        .await
        .unwrap();
    let mut client = TcpStream::connect(bridge.address()).await.unwrap();
    client.write_all(b"GET http://ws-target.invalid/socket HTTP/1.1\r\nHost: ws-target.invalid\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\r\n").await.unwrap();
    assert!(headers(&mut client).await.starts_with(b"HTTP/1.1 101"));
    client.write_all(b"\x81\x02hi\x88\x00").await.unwrap();
    client.shutdown().await.unwrap();
    let mut frames = Vec::new();
    timeout(DEADLINE, client.read_to_end(&mut frames))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frames, b"\x81\x02hi\x88\x00");
    worker.await.unwrap();
    bridge.close().await;
}

#[tokio::test]
async fn handshake_deadline_and_header_budget_are_enforced() {
    let (upstream, address) = listener().await;
    let worker = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let _ = headers(&mut socket).await;
        // Wait for bridge closure, not a timer or retry loop.
        let mut tail = Vec::new();
        socket.read_to_end(&mut tail).await.unwrap();
    });
    let bridge = ProxyBridge::start_with_options(
        ProxyConfig::parse(&format!("http://{address}")).unwrap(),
        ProxyBridgeOptions {
            handshake_timeout: Duration::from_millis(150),
            max_header_bytes: 1024,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        exchange(&bridge, b"CONNECT remote-only.invalid:443 HTTP/1.1\r\n\r\n")
            .await
            .starts_with(b"HTTP/1.1 502")
    );
    worker.await.unwrap();
    let oversized = format!(
        "GET http://target/ HTTP/1.1\r\nX-Large: {}\r\n\r\n",
        "x".repeat(2000)
    );
    assert!(
        exchange(&bridge, oversized.as_bytes())
            .await
            .starts_with(b"HTTP/1.1 400")
    );
    bridge.close().await;
}

#[tokio::test]
async fn a_large_tunnel_is_streamed_without_truncation() {
    let (upstream, address) = listener().await;
    let expected: Vec<_> = (0..512 * 1024).map(|index| (index % 251) as u8).collect();
    let server_expected = expected.clone();
    let worker = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let _ = headers(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 Connected\r\n\r\n")
            .await
            .unwrap();
        let mut body = Vec::new();
        socket.read_to_end(&mut body).await.unwrap();
        assert_eq!(body, server_expected);
        socket.write_all(&body).await.unwrap();
        socket.shutdown().await.unwrap();
    });
    let bridge = ProxyBridge::start(ProxyConfig::parse(&format!("http://{address}")).unwrap())
        .await
        .unwrap();
    let mut client = TcpStream::connect(bridge.address()).await.unwrap();
    client
        .write_all(b"CONNECT remote-only.invalid:443 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    assert!(headers(&mut client).await.starts_with(b"HTTP/1.1 200"));
    client.write_all(&expected).await.unwrap();
    client.shutdown().await.unwrap();
    let mut received = Vec::new();
    timeout(DEADLINE, client.read_to_end(&mut received))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received, expected);
    worker.await.unwrap();
    assert_eq!(bridge.stats().client_bytes, 512 * 1024);
    assert_eq!(bridge.stats().upstream_bytes, 512 * 1024);
    bridge.close().await;
}

#[tokio::test]
async fn close_stops_listener_and_drop_cancels_active_tunnel() {
    let (upstream, address) = listener().await;
    let worker = tokio::spawn(async move {
        let (mut socket, _) = upstream.accept().await.unwrap();
        let _ = headers(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 Connected\r\n\r\n")
            .await
            .unwrap();
        let mut byte = [0];
        assert_eq!(
            timeout(DEADLINE, socket.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    });
    let bridge = ProxyBridge::start(ProxyConfig::parse(&format!("http://{address}")).unwrap())
        .await
        .unwrap();
    let mut client = TcpStream::connect(bridge.address()).await.unwrap();
    client
        .write_all(b"CONNECT remote-only.invalid:443 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let _ = headers(&mut client).await;
    drop(bridge);
    worker.await.unwrap();
    let bridge = ProxyBridge::start(ProxyConfig::parse(&format!("http://{address}")).unwrap())
        .await
        .unwrap();
    let endpoint = bridge.address();
    bridge.close().await;
    assert!(TcpStream::connect(endpoint).await.is_err());
}
