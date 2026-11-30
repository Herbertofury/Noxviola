#![cfg(feature = "runtime")]

use noxviola_cloak::{
    automation::{Browser, ContextOptions},
    runtime::LaunchRequest,
    server::{ServeOptions, ServerHandle},
};
use serde_json::Value;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

fn options(directory: &std::path::Path) -> ServeOptions {
    ServeOptions::new(LaunchRequest::new(
        directory.join("missing-browser"),
        directory.join("runtime"),
    ))
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

#[tokio::test]
async fn server_is_lazy_loopback_only_and_shuts_down_without_browser_work() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let server = ServerHandle::start(options(root.path())).await.unwrap();
    assert!(server.address().ip().is_loopback());
    let status: Value = client()
        .get(format!("http://{}/profiles", server.address()))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["status"], "ok");
    assert_eq!(status["profiles"].as_array().unwrap().len(), 0);
    assert_eq!(status["report"]["launched"], 0);
    let report = tokio::time::timeout(Duration::from_secs(3), server.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.launched, 0);
    assert_eq!(report.closed, 0);
    assert!(
        !root.path().join("runtime").exists(),
        "status must not start an engine or create profiles"
    );
}

#[tokio::test]
async fn bearer_and_origin_guards_run_before_any_launch() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let mut config = options(root.path());
    config.bearer_token = Some("test-secret-never-in-response".into());
    assert!(!format!("{config:?}").contains("test-secret"));
    let server = ServerHandle::start(config).await.unwrap();
    let origin = format!("http://{}", server.address());
    let http = client();
    for supplied in [
        None,
        Some("Bearer wrong"),
        Some("Basic test-secret-never-in-response"),
    ] {
        let mut request = http.get(format!("{origin}/json/version?seed=one"));
        if let Some(header) = supplied {
            request = request.header("Authorization", header);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 401);
        assert!(!response.text().await.unwrap().contains("test-secret"));
    }
    let denied = http
        .get(format!("{origin}/profiles"))
        .bearer_auth("test-secret-never-in-response")
        .header("Origin", "https://unrelated.example")
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
    let allowed = http
        .get(format!("{origin}/profiles"))
        .bearer_auth("test-secret-never-in-response")
        .header("Origin", &origin)
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), 200);
    assert_eq!(server.shutdown().await.unwrap().launched, 0);
}

#[tokio::test]
async fn loopback_host_rebinding_and_invalid_profile_keys_are_rejected() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let server = ServerHandle::start(options(root.path())).await.unwrap();
    let origin = format!("http://{}", server.address());
    let http = client();
    assert_eq!(
        http.get(format!("{origin}/profiles"))
            .header("Host", "unrelated.example")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        http.get(format!("{origin}/profiles"))
            .header("Origin", "null")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    for key in ["../outside", "__default__", "a/b", "", "snowman-☃"] {
        let mut url = url::Url::parse(&format!("{origin}/json/version")).unwrap();
        url.query_pairs_mut().append_pair("seed", key);
        let response = http.get(url).send().await.unwrap();
        assert_eq!(response.status(), 400, "key {key:?}");
    }
    assert_eq!(server.shutdown().await.unwrap().launch_failures, 0);
}

#[tokio::test]
async fn failed_launch_releases_budget_and_close_is_idempotent() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let mut config = options(root.path());
    config.max_sessions = 1;
    let server = ServerHandle::start(config).await.unwrap();
    let origin = format!("http://{}", server.address());
    let http = client();
    for seed in ["one", "two"] {
        let mut url = url::Url::parse(&format!("{origin}/json/version")).unwrap();
        url.query_pairs_mut().append_pair("seed", seed);
        let response = http.get(url).send().await.unwrap();
        assert_eq!(response.status(), 502);
        let status: Value = http
            .get(format!("{origin}/profiles"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(status["profiles"].as_array().unwrap().is_empty());
    }
    for route in ["/profiles/missing/close", "/fingerprint/missing/close"] {
        let closed: Value = http
            .post(format!("{origin}{route}"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(closed["terminated"], false);
    }
    let report = server.shutdown().await.unwrap();
    assert_eq!(report.launch_failures, 2);
    assert_eq!(report.launched, 0);
}

#[test]
fn non_loopback_and_invalid_pool_configuration_fail_before_binding() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let mut config = options(root.path());
    config.bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
    assert!(config.validate().is_err());
    config.bearer_token = Some("configured-token".into());
    assert!(config.validate().is_ok());
    config.max_sessions = 0;
    assert!(config.validate().is_err());
    config.max_sessions = 1;
    config.max_in_flight_commands = 0;
    assert!(config.validate().is_err());
    config.max_in_flight_commands = 1;
    config.launch.profile = Some(root.path().join("one-shared-profile"));
    assert!(config.validate().is_err());
    config.launch.profile = None;
    config.public_base_url = Some("https://gateway.example/path?secret=bad".into());
    assert!(config.validate().is_err());
}

#[test]
fn server_accepts_supported_target_defaults_and_rejects_unknown_client_options() {
    let root = tempfile::tempdir().unwrap();
    for (field, value) in [
        ("user_agent", serde_json::json!("Test browser")),
        ("viewport", serde_json::json!({"width": 800, "height": 600})),
        ("color_scheme", serde_json::json!("dark")),
        ("permissions", serde_json::json!(["geolocation"])),
        (
            "extra_http_headers",
            serde_json::json!({"X-Test": "fixture"}),
        ),
        (
            "storage_state",
            serde_json::json!({"cookies": [], "origins": []}),
        ),
        (
            "geolocation",
            serde_json::json!({"latitude": 1, "longitude": 2, "accuracy": 1}),
        ),
        ("offline", serde_json::json!(true)),
        ("java_script_enabled", serde_json::json!(false)),
        ("ignore_https_errors", serde_json::json!(true)),
        ("accept_downloads", serde_json::json!(true)),
        ("device_scale_factor", serde_json::json!(2)),
        ("is_mobile", serde_json::json!(true)),
        ("has_touch", serde_json::json!(true)),
        ("reduced_motion", serde_json::json!("reduce")),
        ("forced_colors", serde_json::json!("active")),
    ] {
        let mut config = options(root.path());
        config.launch.options.context =
            serde_json::from_value(serde_json::json!({field: value})).unwrap();
        assert!(
            config.validate().is_ok(),
            "target attachment should accept context.{field}"
        );
        config.launch.engine = noxviola_cloak::runtime::EngineKind::CloakChromium;
        assert!(
            config.validate().is_ok(),
            "the bridge also supports an explicitly selected Cloak engine"
        );
    }
    let mut config = options(root.path());
    config.launch.options.context.no_viewport = true;
    assert!(
        config.validate().is_ok(),
        "native/no-viewport is already the process default"
    );
    config.launch.options.timezone = Some("America/Denver".into());
    config.launch.options.locale = Some("en-US".into());
    assert!(config.validate().is_ok());
    config.launch.engine = noxviola_cloak::runtime::EngineKind::CloakChromium;
    assert!(
        config.validate().is_ok(),
        "Cloak process-level timezone/locale flags remain selectable"
    );
    config
        .launch
        .options
        .context
        .extra
        .insert("unknown_policy".into(), serde_json::json!(true));
    assert!(
        config
            .validate()
            .unwrap_err()
            .to_string()
            .contains("context.unknown_policy")
    );
    config.launch.options.context.extra.clear();
    config.launch.options.context.base_url = Some("https://example.test/".into());
    assert!(
        config
            .validate()
            .unwrap_err()
            .to_string()
            .contains("context.base_url")
    );
}

#[tokio::test]
async fn chromium_query_defaults_reach_managed_initialization() {
    let root = tempfile::tempdir().unwrap();
    let server = ServerHandle::start(options(root.path())).await.unwrap();
    let http = client();
    for query in ["timezone=America%2FDenver", "locale=en-US", "geoip=true"] {
        let response = http
            .get(format!(
                "http://{}/json/version?seed=one&{query}",
                server.address()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 502);
    }
    let report = server.shutdown().await.unwrap();
    assert_eq!(report.launched, 0);
    assert_eq!(report.launch_failures, 3);
}

#[tokio::test]
async fn reverse_proxy_discovery_origin_is_explicit_not_forwarded_header_controlled() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let mut config = options(root.path());
    config.bearer_token = Some("test-token".into());
    config.public_base_url = Some("https://gateway.example".into());
    let server = ServerHandle::start(config).await.unwrap();
    let response = client()
        .get(format!("http://{}/profiles", server.address()))
        .bearer_auth("test-token")
        .header("Origin", "https://gateway.example")
        .header("X-Forwarded-Host", "attacker.example")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    server.shutdown().await.unwrap();
}

#[cfg(unix)]
mod process_lifecycle {
    use super::*;
    use axum::{
        Json, Router,
        extract::{WebSocketUpgrade, ws::Message},
        routing::get,
    };
    use noxviola_cloak::{runtime::ProcessEvent, server::ServerError};
    use serde_json::json;
    use std::{os::unix::fs::PermissionsExt, path::Path};
    use tokio::{
        net::TcpListener,
        sync::{broadcast, mpsc, watch},
        task::JoinHandle,
    };

    fn fixture_options(
        root: &Path,
        endpoint: Option<&str>,
    ) -> (ServeOptions, broadcast::Receiver<ProcessEvent>) {
        let executable = root.join("fixture-browser");
        let readiness = endpoint
            .map(|url| format!("printf '%s\\n' 'DevTools listening on {url}' >&2\n"))
            .unwrap_or_default();
        std::fs::write(
            &executable,
            format!("#!/bin/sh\n{readiness}exec sleep 60\n"),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (lifecycle, events) = broadcast::channel(8);
        let mut launch = LaunchRequest::new(executable, root.join("runtime"));
        launch.lifecycle = Some(lifecycle);
        launch.startup_timeout = Duration::from_secs(5);
        launch.shutdown_timeout = Duration::from_millis(50);
        let mut options = ServeOptions::new(launch);
        options.max_sessions = 1;
        (options, events)
    }

    async fn spawned(events: &mut broadcast::Receiver<ProcessEvent>) -> std::path::PathBuf {
        match tokio::time::timeout(Duration::from_secs(3), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            ProcessEvent::Spawned { profile, .. } => profile,
            _ => panic!("expected spawn event before cleanup"),
        }
    }

    // A socket fixture acknowledges Browser.close, while a real child process
    // deliberately stays alive. This verifies that CDP acknowledgement alone
    // cannot become a successful process-cleanup receipt.
    async fn mock_engine() -> (String, JoinHandle<()>) {
        let (endpoint, worker, _, _) = mock_engine_with_commands().await;
        (endpoint, worker)
    }

    async fn mock_engine_with_commands() -> (
        String,
        JoinHandle<()>,
        mpsc::UnboundedReceiver<Value>,
        watch::Sender<bool>,
    ) {
        let (observed, commands) = mpsc::unbounded_channel();
        let (release, _) = watch::channel(false);
        let release_handler = release.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "ws://{}/devtools/browser/fixture",
            listener.local_addr().unwrap()
        );
        let version = serde_json::json!({
            "Browser": "Lifecycle fixture/1.0",
            "Protocol-Version": "1.3",
            "webSocketDebuggerUrl": endpoint,
        });
        let router = Router::new()
            .route(
                "/json/version",
                get(move || {
                    let version = version.clone();
                    async move { Json(version) }
                }),
            )
            .route(
                "/devtools/browser/fixture",
                get(move |upgrade: WebSocketUpgrade| {
                    let observed = observed.clone();
                    let mut release = release_handler.subscribe();
                    async move {
                    upgrade.on_upgrade(|mut socket| async move {
                        while let Some(Ok(message)) = socket.recv().await {
                            if let Message::Text(text) = message {
                                let request: Value = serde_json::from_str(&text).unwrap();
                                let _ = observed.send(request.clone());
                                assert!(matches!(
                                    request["method"].as_str(),
                                    Some("Browser.getVersion" | "Browser.close" | "Target.setAutoAttach" | "Target.getTargetInfo")
                                ));
                                if request["params"]["fixtureHold"] == true { continue; }
                                if request["params"]["fixtureRejectAfterRelease"] == true {
                                    while !*release.borrow_and_update() {
                                        if release.changed().await.is_err() { return; }
                                    }
                                }
                                let response = if request["params"]["fixtureReject"] == true || request["params"]["fixtureRejectAfterRelease"] == true {
                                    json!({"id": request["id"], "error": {"code": -32602, "message": "fixture rejected close"}})
                                } else if request["method"] == "Target.getTargetInfo" {
                                    json!({"id": request["id"], "result": {"targetInfo": {"targetId": "browser", "type": "browser"}}})
                                } else {
                                    json!({"id": request["id"], "result": {}})
                                };
                                if socket
                                    .send(Message::Text(response.to_string().into()))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            } else if matches!(message, Message::Close(_)) {
                                break;
                            }
                        }
                    }) }
                }),
            );
        let worker = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (endpoint, worker, commands, release)
    }

    #[tokio::test]
    async fn remote_close_reserves_reuse_until_reaped_and_rejected_close_restores_availability() {
        for bridge in [false, true] {
            let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
            let (endpoint, engine) = mock_engine().await;
            let (mut options, mut events) = fixture_options(root.path(), Some(&endpoint));
            if bridge {
                options
                    .launch
                    .options
                    .context
                    .extra_http_headers
                    .insert("X-Fixture".into(), "defaults-active".into());
            }
            let server = ServerHandle::start(options).await.unwrap();
            let origin = format!("http://{}", server.address());
            let url = format!("{origin}/json/version?seed=one");
            let version: Value = client()
                .get(&url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let profile = spawned(&mut events).await;
            let remote = noxviola_cloak::cdp::CdpClient::connect(
                version["webSocketDebuggerUrl"].as_str().unwrap(),
                Default::default(),
            )
            .await
            .unwrap();
            assert!(
                remote
                    .execute("Browser.close", json!({"fixtureReject":true}), None)
                    .await
                    .is_err()
            );
            client()
                .get(&url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let status: Value = client()
                .get(format!("{origin}/profiles"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(
                status["report"]["launched"], 1,
                "native rejection must release the closing reservation"
            );
            assert_eq!(status["report"]["closed"], 0);
            assert!(profile.exists());

            // The fixture replies without closing either backend WebSocket or
            // its real child. The relay must flush the acknowledgement, reserve
            // the old process, and own teardown even while the client remains.
            remote
                .execute("Browser.close", json!({}), None)
                .await
                .unwrap();
            client()
                .get(&url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let status: Value = client()
                .get(format!("{origin}/profiles"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(
                status["report"]["launched"], 2,
                "discovery reused an acknowledged-closing process (bridge={bridge})"
            );
            assert_eq!(status["report"]["closed"], 1);
            assert!(
                matches!(
                    events.try_recv(),
                    Ok(ProcessEvent::Stopped {
                        termination_verified: true,
                        temporary_profile_removed: true,
                        ..
                    })
                ),
                "replacement must follow verified cleanup"
            );
            let replacement = spawned(&mut events).await;
            assert!(!profile.exists());
            assert_ne!(profile, replacement);
            remote.close();
            let report = server.shutdown().await.unwrap();
            assert_eq!(report.launched, 2);
            assert_eq!(report.closed, 2);
            assert_eq!(report.cleanup_failures, 0);
            engine.abort();
        }
    }

    #[tokio::test]
    async fn disconnect_during_remote_close_keeps_independent_cleanup_ownership() {
        for bridge in [false, true] {
            let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
            let (endpoint, engine, mut commands, _) = mock_engine_with_commands().await;
            let (mut options, mut events) = fixture_options(root.path(), Some(&endpoint));
            if bridge {
                options
                    .launch
                    .options
                    .context
                    .extra_http_headers
                    .insert("X-Fixture".into(), "defaults-active".into());
            }
            let server = ServerHandle::start(options).await.unwrap();
            let origin = format!("http://{}", server.address());
            let url = format!("{origin}/json/version?seed=one");
            let version: Value = client()
                .get(&url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let profile = spawned(&mut events).await;
            let remote = noxviola_cloak::cdp::CdpClient::connect(
                version["webSocketDebuggerUrl"].as_str().unwrap(),
                Default::default(),
            )
            .await
            .unwrap();
            let closing = remote.clone();
            let pending = tokio::spawn(async move {
                closing
                    .execute("Browser.close", json!({"fixtureHold":true}), None)
                    .await
            });
            tokio::time::timeout(Duration::from_secs(3), async {
                while let Some(command) = commands.recv().await {
                    if command["params"]["fixtureHold"] == true {
                        break;
                    }
                }
            })
            .await
            .unwrap();
            pending.abort();
            assert!(pending.await.unwrap_err().is_cancelled());
            remote.close();
            client()
                .get(&url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let status: Value = client()
                .get(format!("{origin}/profiles"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(
                status["report"]["launched"], 2,
                "lost client must not strand a closing reservation (bridge={bridge})"
            );
            assert_eq!(status["report"]["closed"], 1);
            assert!(matches!(
                events.try_recv(),
                Ok(ProcessEvent::Stopped {
                    termination_verified: true,
                    temporary_profile_removed: true,
                    ..
                })
            ));
            let replacement = spawned(&mut events).await;
            assert!(!profile.exists());
            assert_ne!(profile, replacement);
            let report = server.shutdown().await.unwrap();
            assert_eq!(report.closed, 2);
            assert_eq!(report.cleanup_failures, 0);
            engine.abort();
        }
    }

    #[tokio::test]
    async fn explicit_teardown_takes_over_an_unacknowledged_remote_close() {
        for bridge in [false, true] {
            for shutdown in [false, true] {
                let root =
                    tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
                let (endpoint, engine, mut commands, _) = mock_engine_with_commands().await;
                let (mut options, mut events) = fixture_options(root.path(), Some(&endpoint));
                if bridge {
                    options
                        .launch
                        .options
                        .context
                        .extra_http_headers
                        .insert("X-Fixture".into(), "defaults-active".into());
                }
                let server = ServerHandle::start(options).await.unwrap();
                let origin = format!("http://{}", server.address());
                let version: Value = client()
                    .get(format!("{origin}/json/version?seed=one"))
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                let profile = spawned(&mut events).await;
                let remote = noxviola_cloak::cdp::CdpClient::connect(
                    version["webSocketDebuggerUrl"].as_str().unwrap(),
                    Default::default(),
                )
                .await
                .unwrap();
                let closing = remote.clone();
                let pending = tokio::spawn(async move {
                    closing
                        .execute("Browser.close", json!({"fixtureHold":true}), None)
                        .await
                });
                tokio::time::timeout(Duration::from_secs(3), async {
                    while let Some(command) = commands.recv().await {
                        if command["params"]["fixtureHold"] == true {
                            return;
                        }
                    }
                    panic!("fixture disappeared before accepting close");
                })
                .await
                .unwrap();
                if !shutdown {
                    let response: Value = client()
                        .post(format!("{origin}/profiles/one/close"))
                        .send()
                        .await
                        .unwrap()
                        .error_for_status()
                        .unwrap()
                        .json()
                        .await
                        .unwrap();
                    assert_eq!(response["terminated"], true);
                    assert_eq!(response["receipt"]["termination_verified"], true);
                }
                let report = tokio::time::timeout(Duration::from_secs(3), server.shutdown())
                    .await
                    .expect("shutdown waited for the unacknowledged remote command")
                    .unwrap();
                assert_eq!(report.closed, 1, "teardown must have one cleanup owner");
                assert_eq!(report.cleanup_failures, 0);
                assert!(matches!(
                    events.try_recv(),
                    Ok(ProcessEvent::Stopped {
                        termination_verified: true,
                        temporary_profile_removed: true,
                        ..
                    })
                ));
                assert!(!profile.exists());
                assert!(
                    tokio::time::timeout(Duration::from_secs(3), pending)
                        .await
                        .unwrap()
                        .unwrap()
                        .is_err()
                );
                remote.close();
                engine.abort();
            }
        }
    }

    #[tokio::test]
    async fn one_remote_rejection_cannot_release_another_connections_successful_close() {
        for bridge in [false, true] {
            let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
            let (endpoint, engine, mut commands, release) = mock_engine_with_commands().await;
            let (mut options, mut events) = fixture_options(root.path(), Some(&endpoint));
            if bridge {
                options
                    .launch
                    .options
                    .context
                    .extra_http_headers
                    .insert("X-Fixture".into(), "defaults-active".into());
            }
            let server = ServerHandle::start(options).await.unwrap();
            let origin = format!("http://{}", server.address());
            let url = format!("{origin}/json/version?seed=one");
            let version: Value = client()
                .get(&url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let profile = spawned(&mut events).await;
            let endpoint = version["webSocketDebuggerUrl"].as_str().unwrap();
            let first = noxviola_cloak::cdp::CdpClient::connect(endpoint, Default::default())
                .await
                .unwrap();
            let second = noxviola_cloak::cdp::CdpClient::connect(endpoint, Default::default())
                .await
                .unwrap();
            let closing = first.clone();
            let rejected = tokio::spawn(async move {
                closing
                    .execute(
                        "Browser.close",
                        json!({"fixtureRejectAfterRelease":true}),
                        None,
                    )
                    .await
            });
            tokio::time::timeout(Duration::from_secs(3), async {
                while let Some(command) = commands.recv().await {
                    if command["params"]["fixtureRejectAfterRelease"] == true {
                        return;
                    }
                }
                panic!("fixture disappeared before accepting close");
            })
            .await
            .unwrap();
            second
                .execute("Browser.close", json!({}), None)
                .await
                .unwrap();
            release.send_replace(true);
            assert!(
                tokio::time::timeout(Duration::from_secs(3), rejected)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_err()
            );
            client()
                .get(&url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let status: Value = client()
                .get(format!("{origin}/profiles"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(
                status["report"]["launched"], 2,
                "one rejected close released a different successful command (bridge={bridge})"
            );
            assert_eq!(status["report"]["closed"], 1);
            assert!(matches!(
                events.try_recv(),
                Ok(ProcessEvent::Stopped {
                    termination_verified: true,
                    temporary_profile_removed: true,
                    ..
                })
            ));
            let replacement = spawned(&mut events).await;
            assert!(!profile.exists());
            assert_ne!(profile, replacement);
            first.close();
            second.close();
            let report = server.shutdown().await.unwrap();
            assert_eq!(report.closed, 2);
            assert_eq!(report.cleanup_failures, 0);
            engine.abort();
        }
    }

    #[tokio::test]
    async fn remote_close_tracking_rejects_duplicates_and_overflow_without_leaking_ownership() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as WireMessage;
        for bridge in [false, true] {
            for duplicate in [false, true] {
                let root =
                    tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
                let (endpoint, engine, mut commands, _) = mock_engine_with_commands().await;
                let (mut options, mut events) = fixture_options(root.path(), Some(&endpoint));
                options.max_in_flight_commands = 1;
                if bridge {
                    options
                        .launch
                        .options
                        .context
                        .extra_http_headers
                        .insert("X-Fixture".into(), "defaults-active".into());
                }
                let server = ServerHandle::start(options).await.unwrap();
                let origin = format!("http://{}", server.address());
                let url = format!("{origin}/json/version?seed=one");
                let version: Value = client()
                    .get(&url)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                let profile = spawned(&mut events).await;
                let (mut socket, _) = tokio_tungstenite::connect_async(
                    version["webSocketDebuggerUrl"].as_str().unwrap(),
                )
                .await
                .unwrap();
                socket
                    .send(WireMessage::Text(
                        json!({"id":1,"method":"Browser.close","params":{"fixtureHold":true}})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(3), async {
                    while let Some(command) = commands.recv().await {
                        if command["params"]["fixtureHold"] == true {
                            return;
                        }
                    }
                    panic!("fixture disappeared before accepting close");
                })
                .await
                .unwrap();
                let request = if duplicate {
                    json!({"id":1,"method":"Browser.getVersion","params":{}})
                } else {
                    json!({"id":2,"method":"Browser.close","params":{"fixtureHold":true}})
                };
                socket
                    .send(WireMessage::Text(request.to_string().into()))
                    .await
                    .unwrap();
                let closed = tokio::time::timeout(Duration::from_secs(3), socket.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                let WireMessage::Close(Some(frame)) = closed else {
                    panic!("tracking violation must explicitly close the relay: {closed:?}");
                };
                assert_eq!(u16::from(frame.code), if duplicate { 1008 } else { 1013 });
                client()
                    .get(&url)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap();
                let status: Value = client()
                    .get(format!("{origin}/profiles"))
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                assert_eq!(status["report"]["launched"], 2);
                assert_eq!(status["report"]["closed"], 1);
                assert!(matches!(
                    events.try_recv(),
                    Ok(ProcessEvent::Stopped {
                        termination_verified: true,
                        temporary_profile_removed: true,
                        ..
                    })
                ));
                let replacement = spawned(&mut events).await;
                assert!(!profile.exists());
                assert_ne!(profile, replacement);
                let report = server.shutdown().await.unwrap();
                assert_eq!(report.closed, 2);
                assert_eq!(report.cleanup_failures, 0);
                engine.abort();
            }
        }
    }

    fn obstruct_cleanup(root: &Path, profile: &Path) {
        // Only this test's disposable data is changed. Retain the real directory
        // for TempDir teardown, but make the owned cleanup path non-directory.
        std::fs::rename(profile, root.join("retained-profile")).unwrap();
        std::fs::write(profile, "cleanup obstruction fixture").unwrap();
    }

    #[tokio::test]
    async fn shutdown_cancels_startup_and_waits_for_child_and_profile_cleanup() {
        let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let (options, mut events) = fixture_options(root.path(), None);
        let server = ServerHandle::start(options).await.unwrap();
        let url = format!("http://{}/json/version?seed=starting", server.address());
        let discovery = tokio::spawn(async move { client().get(url).send().await.unwrap() });
        let profile = spawned(&mut events).await;
        assert!(profile.exists());
        let report = tokio::time::timeout(Duration::from_secs(3), server.shutdown())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                events.try_recv(),
                Ok(ProcessEvent::Stopped {
                    temporary_profile_removed: true,
                    ..
                })
            ),
            "shutdown returned before the child actor confirmed process and profile cleanup"
        );
        assert!(!profile.exists());
        assert_eq!(discovery.await.unwrap().status(), 503);
        assert_eq!(report.launched, 0);
        assert_eq!(report.closed, 0);
        assert_eq!(report.launch_failures, 1);
        assert_eq!(report.cleanup_failures, 0);
        assert_eq!(report.retained_sessions, 0);
    }

    #[tokio::test]
    async fn close_receipt_reports_forced_exit_and_verified_profile_removal() {
        let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let (endpoint, engine) = mock_engine().await;
        let (options, mut events) = fixture_options(root.path(), Some(&endpoint));
        let server = ServerHandle::start(options).await.unwrap();
        let origin = format!("http://{}", server.address());
        client()
            .get(format!("{origin}/json/version?seed=one"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let profile = spawned(&mut events).await;
        let closed: Value = client()
            .post(format!("{origin}/profiles/one/close"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(closed["terminated"], true);
        assert_eq!(closed["receipt"]["forced"], true);
        assert_eq!(closed["receipt"]["exited_successfully"], false);
        assert_eq!(closed["receipt"]["termination_verified"], true);
        assert_eq!(closed["receipt"]["termination_scope"], "unix_process_group");
        assert_eq!(closed["receipt"]["temporary_profile_removed"], true);
        assert_eq!(closed["report"]["forced_terminations"], 1);
        assert_eq!(closed["report"]["unsuccessful_exits"], 1);
        assert_eq!(closed["report"]["last_shutdown"], closed["receipt"]);
        assert!(matches!(
            events.try_recv(),
            Ok(ProcessEvent::Stopped {
                forced: true,
                temporary_profile_removed: true,
                ..
            })
        ));
        assert!(!profile.exists());
        let report = server.shutdown().await.unwrap();
        assert_eq!(report.launched, 1);
        assert_eq!(report.closed, 1);
        assert_eq!(report.forced_terminations, 1);
        assert_eq!(report.unsuccessful_exits, 1);
        assert_eq!(report.cleanup_failures, 0);
        assert_eq!(report.retained_sessions, 0);
        engine.abort();
    }

    #[tokio::test]
    async fn close_cleanup_failure_is_reported_and_retains_the_process_budget() {
        let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let (endpoint, engine) = mock_engine().await;
        let (options, mut events) = fixture_options(root.path(), Some(&endpoint));
        let server = ServerHandle::start(options).await.unwrap();
        let origin = format!("http://{}", server.address());
        client()
            .get(format!("{origin}/json/version?seed=one"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let profile = spawned(&mut events).await;
        obstruct_cleanup(root.path(), &profile);
        let response = client()
            .post(format!("{origin}/profiles/one/close"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 503);
        let closed: Value = response.json().await.unwrap();
        assert_eq!(closed["terminated"], false);
        assert_eq!(closed["receipt"], Value::Null);
        assert_eq!(closed["report"]["closed"], 0);
        assert_eq!(closed["report"]["cleanup_failures"], 1);
        assert_eq!(closed["report"]["retained_sessions"], 1);
        assert!(
            !closed
                .to_string()
                .contains(&root.path().display().to_string())
        );
        assert_eq!(
            client()
                .get(format!("{origin}/json/version?seed=two"))
                .send()
                .await
                .unwrap()
                .status(),
            429
        );
        assert_eq!(
            client()
                .get(format!("{origin}/json/version?seed=one"))
                .send()
                .await
                .unwrap()
                .status(),
            503
        );
        let ServerError::CleanupIncomplete { report } = server.shutdown().await.unwrap_err() else {
            panic!("shutdown must preserve the unverified cleanup report");
        };
        assert_eq!(report.cleanup_failures, 1);
        assert_eq!(report.retained_sessions, 1);
        assert_eq!(report.closed, 0);
        engine.abort();
    }

    #[tokio::test]
    async fn failed_start_cleanup_keeps_capacity_reserved_until_shutdown() {
        let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let (mut options, mut events) = fixture_options(root.path(), None);
        options.launch.startup_timeout = Duration::from_millis(500);
        let server = ServerHandle::start(options).await.unwrap();
        let origin = format!("http://{}", server.address());
        let url = format!("{origin}/json/version?seed=one");
        let discovery = tokio::spawn(async move { client().get(url).send().await.unwrap() });
        let profile = spawned(&mut events).await;
        obstruct_cleanup(root.path(), &profile);
        assert_eq!(discovery.await.unwrap().status(), 503);
        assert_eq!(
            client()
                .get(format!("{origin}/json/version?seed=two"))
                .send()
                .await
                .unwrap()
                .status(),
            429
        );
        let ServerError::CleanupIncomplete { report } = server.shutdown().await.unwrap_err() else {
            panic!("startup cleanup failure cannot silently free capacity");
        };
        assert_eq!(report.launch_failures, 1);
        assert_eq!(report.launched, 0);
        assert_eq!(report.cleanup_failures, 1);
        assert_eq!(report.retained_sessions, 1);
    }
}

#[tokio::test]
#[ignore = "requires NOXVIOLA_TEST_BROWSER; spawns disposable browser processes on a host supporting browser IPC"]
async fn real_server_reuses_profiles_proxies_cdp_and_enforces_process_budget() {
    let executable =
        std::env::var_os("NOXVIOLA_TEST_BROWSER").expect("NOXVIOLA_TEST_BROWSER required");
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let mut launch = LaunchRequest::new(executable, root.path());
    launch.options.args.push("--disable-dev-shm-usage".into());
    if std::env::var_os("NOXVIOLA_TEST_NO_SANDBOX").is_some() {
        launch.options.args.push("--no-sandbox".into());
    }
    let mut config = ServeOptions::new(launch);
    config.max_sessions = 2;
    let server = ServerHandle::start(config).await.unwrap();
    let origin = format!("http://{}", server.address());
    let http = client();
    let first = http.get(format!("{origin}/json/version?seed=11111"));
    let simultaneous = http.get(format!("{origin}/json/version?fingerprint=11111"));
    let (first, simultaneous) = tokio::join!(first.send(), simultaneous.send());
    let first: Value = first
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let simultaneous: Value = simultaneous
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        first["webSocketDebuggerUrl"],
        simultaneous["webSocketDebuggerUrl"]
    );
    let status: Value = http
        .get(format!("{origin}/profiles"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        status["report"]["launched"], 1,
        "concurrent same-key discovery must launch once"
    );
    let browser = Browser::connect(first["webSocketDebuggerUrl"].as_str().unwrap())
        .await
        .unwrap();
    let context = browser
        .new_context(ContextOptions::default())
        .await
        .unwrap();
    let page = context.new_page().await.unwrap();
    page.goto("data:text/html,<title>CDP gateway</title>")
        .await
        .unwrap();
    assert_eq!(page.title().await.unwrap(), "CDP gateway");
    let targets: Value = http
        .get(format!("{origin}/json/list?seed=11111"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        targets
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["webSocketDebuggerUrl"].as_str())
            .all(|url| url.starts_with(&format!(
                "ws://{}/fingerprint/11111/devtools/",
                server.address()
            )))
    );
    assert_eq!(
        http.get(format!("{origin}/json/version?seed=22222"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        http.get(format!("{origin}/json/version?seed=33333"))
            .send()
            .await
            .unwrap()
            .status(),
        429
    );
    context.close().await.unwrap();
    browser.close().await.unwrap();
    let restarted: Value = http
        .get(format!("{origin}/json/version?seed=11111"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(
        restarted["webSocketDebuggerUrl"], first["webSocketDebuggerUrl"],
        "a browser closed through CDP must be reaped and relaunched"
    );
    let closed: Value = http
        .post(format!("{origin}/fingerprint/11111/close"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(closed["terminated"], true);
    assert_eq!(
        http.get(format!("{origin}/json/version?seed=33333"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let report = server.shutdown().await.unwrap();
    assert_eq!(report.launched, 4);
    assert_eq!(report.closed, 4);
    assert_eq!(report.launch_failures, 0);
}

#[tokio::test]
#[ignore = "requires NOXVIOLA_TEST_BROWSER; real remote target settings and isolated storage bootstrap"]
async fn real_server_initializes_remote_contexts_before_page_scripts_and_restores_storage_once() {
    use axum::{Router, http::HeaderMap, response::Html, routing::get};
    let executable =
        std::env::var_os("NOXVIOLA_TEST_BROWSER").expect("NOXVIOLA_TEST_BROWSER required");
    let document = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", document.local_addr().unwrap());
    let document_router = Router::new().route("/", get(|headers: HeaderMap| async move {
        let observed = serde_json::json!({"configured": headers.get("x-noxviola").and_then(|value| value.to_str().ok()), "language": headers.get("accept-language").and_then(|value| value.to_str().ok())});
        Html(format!("<!doctype html><script>window.first = {{width: innerWidth, screenWidth: screen.width, scale: devicePixelRatio, language: navigator.language, timezone: Intl.DateTimeFormat().resolvedOptions().timeZone, saved: localStorage.getItem('saved'), cookie: document.cookie, headers: {observed}}};</script><title>Remote defaults</title>"))
    }));
    let document_worker = tokio::spawn(async move {
        axum::serve(document, document_router).await.unwrap();
    });
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let mut launch = LaunchRequest::new(executable, root.path());
    if std::env::var_os("NOXVIOLA_TEST_NO_SANDBOX").is_some() {
        launch.options.sandbox = false;
    }
    launch.options.locale = Some("fr-FR".into());
    launch.options.timezone = Some("America/Denver".into());
    launch.options.context.viewport = Some(noxviola_cloak::config::Viewport {
        width: 800,
        height: 600,
    });
    launch.options.context.screen = Some(noxviola_cloak::config::Viewport {
        width: 1440,
        height: 900,
    });
    launch.options.context.device_scale_factor = Some(2.0);
    launch
        .options
        .context
        .extra_http_headers
        .insert("X-Noxviola".into(), "applied".into());
    launch.options.context.storage_state = Some(
        serde_json::json!({"cookies": [{"name": "saved_cookie", "value": "seeded", "url": origin}], "origins": [{"origin": origin, "localStorage": [{"name": "saved", "value": "seeded"}]}]}),
    );
    let server = ServerHandle::start(ServeOptions::new(launch))
        .await
        .unwrap();
    let discovered: Value = client()
        .get(format!(
            "http://{}/json/version?seed=remote",
            server.address()
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let browser = Browser::connect(discovered["webSocketDebuggerUrl"].as_str().unwrap())
        .await
        .unwrap();
    let context = browser.new_context(Default::default()).await.unwrap();
    let page = context.new_page().await.unwrap();
    page.goto(&origin).await.unwrap();
    let observed = page.evaluate("window.first").await.unwrap();
    assert_eq!(observed["width"], 800);
    assert_eq!(observed["screenWidth"], 1440);
    assert_eq!(observed["scale"], 2);
    assert_eq!(observed["language"], "fr-FR");
    assert_eq!(observed["timezone"], "America/Denver");
    assert_eq!(observed["saved"], "seeded");
    assert!(
        observed["cookie"]
            .as_str()
            .unwrap()
            .contains("saved_cookie=seeded")
    );
    assert_eq!(observed["headers"]["configured"], "applied");
    assert!(
        observed["headers"]["language"]
            .as_str()
            .unwrap()
            .starts_with("fr-FR")
    );
    page.evaluate("localStorage.setItem('saved', 'changed'); true")
        .await
        .unwrap();
    let second = context.new_page().await.unwrap();
    second.goto(&origin).await.unwrap();
    assert_eq!(
        second.evaluate("window.first.saved").await.unwrap(),
        "changed",
        "new targets must not replay initial storage state"
    );
    let isolated = browser.new_context(Default::default()).await.unwrap();
    let third = isolated.new_page().await.unwrap();
    third.goto(&origin).await.unwrap();
    assert_eq!(
        third.evaluate("window.first.saved").await.unwrap(),
        "seeded"
    );
    context.close().await.unwrap();
    isolated.close().await.unwrap();
    browser.disconnect();
    let report = server.shutdown().await.unwrap();
    assert_eq!(report.closed, 1);
    assert_eq!(report.cleanup_failures, 0);
    document_worker.abort();
}
