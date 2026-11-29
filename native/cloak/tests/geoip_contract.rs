use noxviola_cloak::{
    config::ProxyConfig,
    geoip::{GeoIpOptions, country_locale, is_public_ip, resolve_exit_ip},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[test]
fn public_addresses_exclude_private_shared_documentation_and_mapped_ranges() {
    for ip in [
        "0.0.0.0",
        "127.0.0.1",
        "10.0.0.1",
        "172.16.1.1",
        "192.168.1.1",
        "100.64.1.1",
        "169.254.1.1",
        "192.0.2.1",
        "198.51.100.1",
        "203.0.113.1",
        "198.18.0.1",
        "224.0.0.1",
        "255.255.255.255",
        "::1",
        "::",
        "fc00::1",
        "fe80::1",
        "2001:db8::1",
        "::ffff:192.168.1.1",
    ] {
        assert!(!is_public_ip(ip.parse().unwrap()), "{ip}");
    }
    for ip in [
        "8.8.8.8",
        "1.1.1.1",
        "93.184.216.34",
        "2606:4700:4700::1111",
        "2001:4860:4860::8888",
        "::ffff:8.8.8.8",
    ] {
        assert!(is_public_ip(ip.parse().unwrap()), "{ip}");
    }
}

#[test]
fn country_mapping_matches_reference_and_unknown_remains_explicit_default() {
    assert_eq!(country_locale("KR"), "ko-KR");
    assert_eq!(country_locale("US"), "en-US");
    assert_eq!(country_locale("SC"), "en-SC");
    assert_eq!(country_locale("ZZ"), "en-US");
}

#[tokio::test]
async fn echo_resolution_uses_the_configured_proxy_and_authentication() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = [0; 4096];
        let n = socket.read(&mut bytes).await.unwrap();
        let request = String::from_utf8_lossy(&bytes[..n]).to_ascii_lowercase();
        assert!(request.starts_with("get http://127.0.0.1:9/ip "));
        assert!(request.contains("proxy-authorization: basic "));
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\n8.8.8.8")
            .await
            .unwrap();
    });
    let proxy = ProxyConfig::parse(&format!("http://tester:secret@{addr}")).unwrap();
    let ip = resolve_exit_ip(
        Some(&proxy),
        &GeoIpOptions {
            endpoints: vec!["http://127.0.0.1:9/ip".into()],
            timeout_seconds: 2,
        },
    )
    .await
    .unwrap();
    assert_eq!(ip.to_string(), "8.8.8.8");
    server.await.unwrap();
}

#[tokio::test]
async fn failed_proxy_does_not_fall_back_to_direct_network() {
    let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = echo.local_addr().unwrap();
    let bad = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_addr = bad.local_addr().unwrap();
    drop(bad);
    let proxy = ProxyConfig::parse(&format!("http://{bad_addr}")).unwrap();
    assert!(
        resolve_exit_ip(
            Some(&proxy),
            &GeoIpOptions {
                endpoints: vec![format!("http://{echo_addr}/ip")],
                timeout_seconds: 1
            }
        )
        .await
        .is_err()
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), echo.accept())
            .await
            .is_err()
    );
}
