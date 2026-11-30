use noxviola_cloak::{
    config::ProxyConfig,
    geoip::{
        GeoIpError, GeoIpOptions, country_locale, is_public_ip, parse_timeout_seconds,
        resolve_exit_ip, resolve_exit_ip_with_timeout,
    },
};
use std::time::Duration;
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

#[test]
fn timeout_values_preserve_fractional_seconds_and_explicit_no_deadline() {
    assert_eq!(
        parse_timeout_seconds(Some("0.125")),
        Some(Duration::from_millis(125))
    );
    assert_eq!(
        parse_timeout_seconds(Some(" 1.5 ")),
        Some(Duration::from_millis(1500))
    );
    assert_eq!(parse_timeout_seconds(Some("0")), None);
    assert_eq!(parse_timeout_seconds(Some("-3.5")), None);
    assert_eq!(
        parse_timeout_seconds(Some("1e-50")),
        Some(Duration::from_nanos(1))
    );
    for value in [
        None,
        Some(""),
        Some("not-a-number"),
        Some("NaN"),
        Some("inf"),
        Some("1e100"),
    ] {
        assert_eq!(parse_timeout_seconds(value), Some(Duration::from_secs(20)));
    }
}

#[tokio::test]
async fn explicit_zero_timeout_options_allow_a_complete_successful_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/ip", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = [0; 2048];
        assert!(socket.read(&mut bytes).await.unwrap() > 0);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\n1.1.1.1")
            .await
            .unwrap();
    });
    let ip = tokio::time::timeout(
        Duration::from_secs(2),
        resolve_exit_ip(
            None,
            &GeoIpOptions {
                endpoints: vec![endpoint],
                timeout_seconds: 0,
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(ip.to_string(), "1.1.1.1");
    server.await.unwrap();
}

#[tokio::test]
async fn one_fractional_deadline_bounds_a_stalled_echo_service() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/ip", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = [0; 2048];
        assert!(socket.read(&mut bytes).await.unwrap() > 0);
        let mut abandoned = [0; 1];
        let _ = socket.read(&mut abandoned).await;
    });
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        resolve_exit_ip_with_timeout(None, &[endpoint], Some(Duration::from_millis(75))),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(GeoIpError::Timeout)));
    server.await.unwrap();
    assert!(matches!(
        resolve_exit_ip_with_timeout(None, &["https://example.org/".into()], Some(Duration::ZERO))
            .await,
        Err(GeoIpError::Timeout)
    ));
}
