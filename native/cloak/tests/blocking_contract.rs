//! Synchronous public API acceptance against actual local CDP WebSocket traffic.
//! The fixture speaks the protocol; it is not a browser or renderer substitute.
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use noxviola_cloak::{
    automation::AutomationError,
    blocking::{self, BlockingError, Browser, ContextOptions, InputCancellation, StorageState},
    cdp::{CdpError, CdpOptions},
    humanize::{InputEvent, InputPlan, TimedInput},
    input::InputError,
    runtime::LaunchRequest,
};
#[cfg(unix)]
use noxviola_cloak::{
    profile::ProfileLease,
    runtime::{ProcessEvent, RuntimeError},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Barrier, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use tokio::{net::TcpListener, sync::oneshot};
use tokio_tungstenite::{accept_async, tungstenite::Message};

#[derive(Default)]
struct WireState {
    requests: Mutex<Vec<Value>>,
    cookies: Mutex<Vec<Value>>,
    text: Mutex<String>,
    sequence: AtomicUsize,
    connections: AtomicUsize,
    close_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

enum Observed {
    Request(Value),
    Disconnected,
}

struct Fixture {
    endpoint: String,
    state: Arc<WireState>,
    observed: mpsc::Receiver<Observed>,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Fixture {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!(
            "ws://{}/devtools/browser/fixture",
            listener.local_addr().unwrap()
        );
        let state = Arc::new(WireState::default());
        let server_state = state.clone();
        let (observed_tx, observed) = mpsc::channel();
        let (stop, mut stopping) = oneshot::channel();
        let worker = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = TcpListener::from_std(listener).unwrap();
                let mut connections = tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        _ = &mut stopping => break,
                        accepted = listener.accept() => {
                            let (tcp, _) = accepted.unwrap();
                            let state = server_state.clone();
                            let observed = observed_tx.clone();
                            connections.spawn(async move {
                                let Ok(mut socket) = accept_async(tcp).await else { return; };
                                state.connections.fetch_add(1, Ordering::AcqRel);
                                let mut pending = Vec::<Value>::new();
                                while let Some(Ok(message)) = socket.next().await {
                                    let Message::Text(text) = message else {
                                        if matches!(message, Message::Close(_)) { break; }
                                        continue;
                                    };
                                    let request: Value = serde_json::from_str(&text).unwrap();
                                    state.requests.lock().unwrap().push(request.clone());
                                    let _ = observed.send(Observed::Request(request.clone()));
                                    let method = request["method"].as_str().unwrap();
                                    if method == "Test.silent" { continue; }
                                    if method == "Test.concurrent" {
                                        pending.push(request);
                                        if pending.len() == 2 {
                                            while let Some(request) = pending.pop() {
                                                let reply = json!({"id":request["id"],"result":request["params"]});
                                                socket.send(Message::Text(reply.to_string().into())).await.unwrap();
                                            }
                                        }
                                        continue;
                                    }
                                    let response = if method == "Test.fail" {
                                        json!({"id":request["id"],"error":{"code":-32601,"message":"fixture method rejected","data":{"retry":false}}})
                                    } else {
                                        json!({"id":request["id"],"result":wire_result(&state, &request)})
                                    };
                                    if socket.send(Message::Text(response.to_string().into())).await.is_err() { break; }
                                    if method == "Page.navigate" {
                                        let event = json!({"method":"Page.lifecycleEvent","sessionId":request["sessionId"],"params":{"frameId":"frame","loaderId":"loader","name":"load"}});
                                        if socket.send(Message::Text(event.to_string().into())).await.is_err() { break; }
                                    }
                                    if method == "Test.emitEvent" {
                                        let event = json!({"method":request["params"]["method"],"sessionId":request["sessionId"],"params":request["params"]["params"]});
                                        if socket.send(Message::Text(event.to_string().into())).await.is_err() { break; }
                                    }
                                    if method == "Browser.close" {
                                        if let Some(hook) = state.close_hook.lock().unwrap().take() { hook(); }
                                        let _ = socket.close(None).await;
                                        break;
                                    }
                                }
                                state.connections.fetch_sub(1, Ordering::AcqRel);
                                let _ = observed.send(Observed::Disconnected);
                            });
                        }
                        _ = connections.join_next(), if !connections.is_empty() => {},
                    }
                }
                connections.abort_all();
                while connections.join_next().await.is_some() {}
            });
        });
        Self {
            endpoint,
            state,
            observed,
            stop: Some(stop),
            worker: Some(worker),
        }
    }

    fn connect(&self) -> Browser {
        Browser::connect_with_options(
            &self.endpoint,
            CdpOptions {
                command_timeout: Duration::from_secs(2),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn wait_for(&self, method: &str) -> Value {
        loop {
            match self.observed.recv_timeout(Duration::from_secs(5)).unwrap() {
                Observed::Request(request) if request["method"] == method => return request,
                _ => {}
            }
        }
    }

    fn disconnected(&self) {
        loop {
            if matches!(
                self.observed.recv_timeout(Duration::from_secs(5)).unwrap(),
                Observed::Disconnected
            ) {
                return;
            }
        }
    }

    fn methods(&self) -> Vec<String> {
        self.state
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r["method"].as_str().unwrap().to_owned())
            .collect()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

fn wire_result(state: &WireState, request: &Value) -> Value {
    match request["method"].as_str().unwrap() {
        "Browser.getVersion" => {
            json!({"product":"WireFixture/1.0","protocolVersion":"1.3","userAgent":"WireFixture/1.0"})
        }
        "Target.createBrowserContext" => {
            json!({"browserContextId":format!("context-{}",state.sequence.fetch_add(1,Ordering::AcqRel))})
        }
        "Target.createTarget" => {
            json!({"targetId":format!("page-{}",state.sequence.fetch_add(1,Ordering::AcqRel))})
        }
        "Target.attachToTarget" => {
            json!({"sessionId":format!("session-{}",request["params"]["targetId"].as_str().unwrap())})
        }
        "Target.getTargets" => json!({"targetInfos":[]}),
        "Target.closeTarget" => json!({"success":true}),
        "Page.getFrameTree" => json!({"frameTree":{"frame":{"id":"frame","url":"about:blank"}}}),
        "Page.createIsolatedWorld" => json!({"executionContextId":7}),
        "Page.navigate" => json!({"frameId":"frame","loaderId":"loader"}),
        "Page.getLayoutMetrics" => json!({"cssContentSize":{"x":0,"y":0,"width":640,"height":480}}),
        "Page.captureScreenshot" => {
            json!({"data":base64::engine::general_purpose::STANDARD.encode(b"wire-screenshot")})
        }
        "Page.printToPDF" => {
            json!({"data":base64::engine::general_purpose::STANDARD.encode(b"%PDF-wire-fixture")})
        }
        "Runtime.evaluate" => {
            let expression = request["params"]["expression"].as_str().unwrap();
            if expression == "fixture.throw" {
                return json!({"exceptionDetails":{"text":"fixture script failed"}});
            }
            let value = if expression.contains("location.protocol") {
                Value::Null
            } else if expression == "fixture.text" {
                json!(*state.text.lock().unwrap())
            } else if expression == "document.title" {
                json!("Synchronous fixture")
            } else if expression == "document.documentElement.outerHTML" {
                json!("<html><title>Synchronous fixture</title></html>")
            } else if expression.contains("querySelectorAll(") && expression.ends_with(".length") {
                json!(2)
            } else if expression.contains("return element.textContent") {
                json!("wire element")
            } else if expression.contains("getAttribute(\"data-test\")") {
                json!("yes")
            } else if expression.contains("return {x,y}") {
                json!({"x":12,"y":34})
            } else if expression.contains("selectedOptions") {
                json!(["chosen"])
            } else {
                json!(true)
            };
            json!({"result":{"type":if value.is_null(){"object"}else{"boolean"},"value":value}})
        }
        "Input.insertText" => {
            *state.text.lock().unwrap() = request["params"]["text"].as_str().unwrap().into();
            json!({})
        }
        "Storage.getCookies" => json!({"cookies":*state.cookies.lock().unwrap()}),
        "Storage.setCookies" => {
            *state.cookies.lock().unwrap() =
                request["params"]["cookies"].as_array().unwrap().clone();
            json!({})
        }
        "Storage.clearCookies" => {
            state.cookies.lock().unwrap().clear();
            json!({})
        }
        _ => json!({}),
    }
}

fn owned_root() -> tempfile::TempDir {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.task/test-blocking");
    std::fs::create_dir_all(&root).unwrap();
    tempfile::tempdir_in(root.canonicalize().unwrap()).unwrap()
}

#[test]
fn synchronous_context_controls_and_origin_scoped_auth_keep_running_between_calls() {
    use blocking::{HttpCredentials, HttpCredentialsSend, Viewport};
    let fixture = Fixture::start();
    let browser = fixture.connect();
    let credentials = HttpCredentials {
        username: "private-user".into(),
        password: "private-password".into(),
        origin: Some("https://protected.example".into()),
        send: HttpCredentialsSend::Always,
    };
    let context = browser
        .new_context(ContextOptions {
            viewport: Some(Viewport {
                width: 800,
                height: 600,
                device_scale_factor: 2.0,
                mobile: false,
            }),
            screen: Some(noxviola_cloak::config::Viewport {
                width: 1920,
                height: 1080,
            }),
            contrast: Some("more".into()),
            bypass_csp: true,
            block_service_workers: true,
            http_credentials: Some(credentials.clone()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        context.options().http_credentials.as_ref(),
        Some(&credentials)
    );
    assert!(!format!("{:?}", context.options()).contains("private-"));
    let page = context.new_page().unwrap();
    let metrics = fixture.wait_for("Emulation.setDeviceMetricsOverride");
    assert_eq!(metrics["params"]["screenWidth"], 1920);
    assert_eq!(metrics["params"]["screenHeight"], 1080);
    let media = fixture.wait_for("Emulation.setEmulatedMedia");
    assert!(
        media["params"]["features"]
            .as_array()
            .unwrap()
            .contains(&json!({"name":"prefers-contrast","value":"more"}))
    );
    assert_eq!(
        fixture.wait_for("Page.setBypassCSP")["params"]["enabled"],
        true
    );
    assert_eq!(
        fixture.wait_for("Network.setBypassServiceWorker")["params"]["bypass"],
        true
    );
    assert!(
        fixture.wait_for("Page.addScriptToEvaluateOnNewDocument")["params"]["source"]
            .as_str()
            .unwrap()
            .contains("ServiceWorkerContainer")
    );
    assert_eq!(
        fixture.wait_for("Fetch.enable")["params"]["handleAuthRequests"],
        true
    );
    let challenge = |id: &str, origin: &str, source: &str| {
        page.execute("Test.emitEvent", json!({"method":"Fetch.authRequired","params":{
            "requestId":id,"authChallenge":{"origin":origin,"source":source,"scheme":"basic","realm":"fixture"}
        }})).unwrap();
        fixture.wait_for("Fetch.continueWithAuth")["params"]["authChallengeResponse"].clone()
    };
    let response = challenge("allowed", "https://protected.example", "Server");
    assert_eq!(response["response"], "ProvideCredentials");
    assert_eq!(response["username"], "private-user");
    assert_eq!(response["password"], "private-password");
    assert_eq!(
        challenge("allowed", "https://protected.example", "Server")["response"],
        "CancelAuth"
    );
    assert_eq!(
        challenge("different", "https://unrelated.example", "Server"),
        json!({"response":"Default"})
    );
    assert_eq!(
        challenge("proxy", "https://protected.example", "Proxy"),
        json!({"response":"Default"})
    );
    for (id, url, expected) in [
        ("preemptive", "https://protected.example/path", true),
        ("outside", "https://unrelated.example/path", false),
    ] {
        page.execute(
            "Test.emitEvent",
            json!({"method":"Fetch.requestPaused","params":{
                "requestId":id,"networkId":id,"request":{"url":url,"headers":{"X-Test":"kept"}}
            }}),
        )
        .unwrap();
        let request = fixture.wait_for("Fetch.continueRequest");
        assert_eq!(request["params"]["requestId"], id);
        let auth = request["params"]["headers"].as_array().and_then(|headers| {
            headers
                .iter()
                .find(|header| header["name"] == "Authorization")
        });
        assert_eq!(auth.is_some(), expected);
        if let Some(auth) = auth {
            assert_eq!(
                auth["value"],
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD
                        .encode("private-user:private-password")
                )
            );
        }
    }
    page.close().unwrap();
    context.close().unwrap();
    browser.close().unwrap();
}

#[test]
fn synchronous_pages_storage_input_and_binary_outputs_use_the_wire() {
    let fixture = Fixture::start();
    let browser = fixture.connect();
    assert_eq!(browser.version().unwrap()["product"], "WireFixture/1.0");
    let context = browser
        .new_context(ContextOptions {
            permissions: vec!["geolocation".into()],
            ..Default::default()
        })
        .unwrap();
    let page = context.new_page().unwrap();
    assert!(context.id().unwrap().starts_with("context-"));
    assert!(page.session_id().starts_with("session-page-"));
    page.goto("https://fixture.invalid/").unwrap();
    assert_eq!(page.title().unwrap(), "Synchronous fixture");
    assert!(page.content().unwrap().contains("<html>"));
    page.set_content("<input id='field'>").unwrap();
    assert_eq!(
        page.screenshot(Default::default()).unwrap(),
        b"wire-screenshot"
    );
    assert_eq!(
        page.pdf(json!({"printBackground":true})).unwrap(),
        b"%PDF-wire-fixture"
    );
    let locator = page.locator("#field");
    assert_eq!(locator.count().unwrap(), 2);
    assert_eq!(
        locator.text_content().unwrap().as_deref(),
        Some("wire element")
    );
    assert_eq!(
        locator.attribute("data-test").unwrap().as_deref(),
        Some("yes")
    );
    locator.click().unwrap();
    locator.fill("synchronous שלום 🎮").unwrap();
    assert_eq!(
        page.evaluate("fixture.text").unwrap(),
        "synchronous שלום 🎮"
    );
    locator.type_text("more").unwrap();
    locator.press("Enter").unwrap();
    assert_eq!(
        locator.select_option(&["chosen".into()]).unwrap(),
        ["chosen"]
    );
    locator.set_checked(true).unwrap();
    locator.wait_for_attached(Duration::from_secs(1)).unwrap();
    page.set_extra_http_headers(&BTreeMap::from([("X-Test".into(), "blocking".into())]))
        .unwrap();
    page.set_offline(true).unwrap();
    page.set_timezone("UTC").unwrap();
    page.set_locale("en-US").unwrap();
    page.mouse_move(2.0, 4.0).unwrap();
    page.scroll(2.0, 4.0, 0.0, 120.0).unwrap();
    let cookies = vec![
        json!({"name":"session","value":"private-value","domain":"fixture.invalid","path":"/"}),
    ];
    context.add_cookies(&cookies).unwrap();
    assert_eq!(context.cookies().unwrap(), cookies);
    let state = context.storage_state().unwrap();
    let root = owned_root();
    let path = root.path().join("state.json");
    context.save_storage_state(&path).unwrap();
    assert_eq!(blocking::read_storage_state(&path).unwrap(), state);
    context.clear_cookies().unwrap();
    context.load_storage_state(&path).unwrap();
    assert_eq!(context.cookies().unwrap(), cookies);
    blocking::write_storage_state(&StorageState::default(), root.path().join("empty.json"))
        .unwrap();
    page.close().unwrap();
    context.close().unwrap();
    browser.close().unwrap();
    let requests = fixture.state.requests.lock().unwrap();
    let navigation = requests
        .iter()
        .find(|r| r["method"] == "Page.navigate")
        .unwrap();
    assert_eq!(navigation["params"]["url"], "https://fixture.invalid/");
    assert_eq!(navigation["sessionId"], page.session_id());
    assert!(requests.iter().any(
        |r| r["method"] == "Input.dispatchMouseEvent" && r["params"]["type"] == "mouseReleased"
    ));
    assert!(requests.iter().any(|r| r["method"] == "Storage.setCookies"
        && r["params"]["browserContextId"] == context.id().unwrap()));
}

#[test]
fn cloned_pages_and_locators_retain_parents_until_ordered_final_cleanup() {
    let fixture = Fixture::start();
    let browser = fixture.connect();
    let context = browser.new_context(Default::default()).unwrap();
    let page = context.new_page().unwrap();
    let cloned = page.clone();
    let locator = page.locator(".item");
    // A pages() snapshot must reuse ownership; dropping it cannot close page.
    drop(context.pages().unwrap());
    assert_eq!(page.evaluate("true").unwrap(), true);
    drop(browser);
    drop(context);
    drop(page);
    assert_eq!(cloned.evaluate("true").unwrap(), true);
    drop(cloned);
    assert_eq!(locator.count().unwrap(), 2);
    drop(locator);
    fixture.disconnected();
    let methods = fixture.methods();
    assert_eq!(
        methods
            .iter()
            .filter(|m| *m == "Target.closeTarget")
            .count(),
        1
    );
    assert_eq!(
        methods
            .iter()
            .filter(|m| *m == "Target.disposeBrowserContext")
            .count(),
        1
    );
    assert!(
        methods
            .iter()
            .position(|m| m == "Target.closeTarget")
            .unwrap()
            < methods
                .iter()
                .position(|m| m == "Target.disposeBrowserContext")
                .unwrap()
    );
    assert_eq!(fixture.state.connections.load(Ordering::Acquire), 0);
}

#[test]
fn chained_locator_snapshots_preserve_selection_and_own_the_executor() {
    let fixture = Fixture::start();
    let browser = fixture.connect();
    let context = browser.new_context(Default::default()).unwrap();
    let page = context.new_page().unwrap();
    let chain = page
        .locator("section[data-card]")
        .filter_text("selected card", true)
        .locator("input[name=token]");
    let mut matches = chain.all().unwrap();
    assert_eq!(matches.len(), 2);
    let retained = matches.remove(1).last().first();
    drop(matches);
    drop(chain);
    drop(page);
    drop(context);
    drop(browser);
    assert_eq!(
        retained.text_content().unwrap().as_deref(),
        Some("wire element")
    );
    let expression = fixture
        .state
        .requests
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|request| request["method"] == "Runtime.evaluate")
        .unwrap()["params"]["expression"]
        .as_str()
        .unwrap()
        .to_owned();
    for selection in [
        "section[data-card]",
        "selected card",
        "input[name=token]",
        "actual === wanted",
        "index === 1",
        "slice(-1)",
        "index === 0",
    ] {
        assert!(
            expression.contains(selection),
            "lost selector step {selection}"
        );
    }
    assert_eq!(fixture.state.connections.load(Ordering::Acquire), 1);
    drop(retained);
    fixture.disconnected();
    let methods = fixture.methods();
    assert_eq!(
        methods
            .iter()
            .filter(|method| *method == "Target.closeTarget")
            .count(),
        1
    );
    assert_eq!(
        methods
            .iter()
            .filter(|method| *method == "Target.disposeBrowserContext")
            .count(),
        1
    );
}

#[test]
fn simultaneous_sync_calls_do_not_serialize_or_mix_response_ids() {
    let fixture = Fixture::start();
    let browser = fixture.connect();
    let barrier = Arc::new(Barrier::new(3));
    let tasks: Vec<_> = (0..2)
        .map(|value| {
            let browser = browser.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                browser
                    .execute("Test.concurrent", json!({"value":value}))
                    .unwrap()
            })
        })
        .collect();
    barrier.wait();
    for (value, task) in tasks.into_iter().enumerate() {
        assert_eq!(task.join().unwrap(), json!({"value":value}));
    }
    browser.disconnect().unwrap();
}

#[test]
fn errors_and_timeouts_survive_the_sync_adapter_and_allow_next_command() {
    let fixture = Fixture::start();
    let browser = Browser::connect_with_options(
        &fixture.endpoint,
        CdpOptions {
            command_timeout: Duration::from_millis(80),
            ..Default::default()
        },
    )
    .unwrap();
    let error = browser.execute("Test.fail", json!({})).unwrap_err();
    assert!(
        matches!(error, BlockingError::Cdp(CdpError::Protocol { code:-32601, ref method, .. }) if method == "Test.fail")
    );
    assert!(matches!(
        browser.execute("Test.silent", json!({})),
        Err(BlockingError::Cdp(CdpError::Timeout { .. }))
    ));
    assert_eq!(browser.version().unwrap()["product"], "WireFixture/1.0");
    let page = browser
        .default_context(Default::default())
        .unwrap()
        .new_page()
        .unwrap();
    assert!(
        matches!(page.evaluate("fixture.throw"), Err(BlockingError::Automation(AutomationError::Evaluation(ref message))) if message == "fixture script failed")
    );
    assert_eq!(page.evaluate("true").unwrap(), true);
    drop(page);
    browser.disconnect().unwrap();
}

#[test]
fn entered_tokio_is_rejected_without_panicking_and_drop_still_cleans_up() {
    let fixture = Fixture::start();
    let browser = fixture.connect();
    let page = browser
        .new_context(Default::default())
        .unwrap()
        .new_page()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        assert!(matches!(
            Browser::connect(&fixture.endpoint),
            Err(BlockingError::AsyncContext)
        ));
        assert!(matches!(
            browser.version(),
            Err(BlockingError::AsyncContext)
        ));
        assert!(matches!(
            page.evaluate("true"),
            Err(BlockingError::AsyncContext)
        ));
        drop(page);
        drop(browser);
    });
    fixture.disconnected();
    assert!(
        fixture
            .methods()
            .iter()
            .any(|m| m == "Target.disposeBrowserContext")
    );
}

#[test]
fn input_cancellation_from_another_thread_releases_held_keys() {
    let fixture = Fixture::start();
    let browser = fixture.connect();
    let page = browser
        .default_context(Default::default())
        .unwrap()
        .new_page()
        .unwrap();
    let cancellation = InputCancellation::new();
    let cancelled = cancellation.clone();
    let moving = page.clone();
    let worker = thread::spawn(move || {
        moving.run_input_plan_cancellable(
            &InputPlan {
                duration_ms: 60_000,
                events: vec![
                    TimedInput {
                        at_ms: 0,
                        event: InputEvent::KeyDown {
                            key: "Shift".into(),
                            code: "ShiftLeft".into(),
                            text: None,
                            modifiers: 8,
                        },
                    },
                    TimedInput {
                        at_ms: 60_000,
                        event: InputEvent::KeyUp {
                            key: "Shift".into(),
                            code: "ShiftLeft".into(),
                            modifiers: 0,
                        },
                    },
                ],
            },
            &cancelled,
        )
    });
    let key = fixture.wait_for("Input.dispatchKeyEvent");
    assert_eq!(key["params"]["type"], "rawKeyDown");
    cancellation.cancel();
    assert!(matches!(
        worker.join().unwrap(),
        Err(BlockingError::Input(InputError::Cancelled {
            cleanup_error: None,
            ..
        }))
    ));
    assert!(page.input_status().unwrap().held_keys.is_empty());
    let release = fixture.wait_for("Input.dispatchKeyEvent");
    assert_eq!(release["params"]["type"], "keyUp");
    page.close().unwrap();
    browser.disconnect().unwrap();
}

#[cfg(unix)]
fn owned_fake_browser(fixture: &Fixture, root: &std::path::Path) -> PathBuf {
    owned_fake_browser_with_deferred_consumer(fixture, root, false)
}

#[cfg(unix)]
fn owned_fake_browser_with_deferred_consumer(
    fixture: &Fixture,
    root: &std::path::Path,
    defer_consumer: bool,
) -> PathBuf {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    // POSIX mkfifo is available on both macOS and Linux; rustix's mkfifoat
    // wrapper is not exposed on Darwin. Keep the actual FIFO lifecycle test.
    let pipe = |name: &str| {
        let path = root.join(name);
        let created = std::process::Command::new("mkfifo")
            .args(["-m", "600"])
            .arg(&path)
            .output()
            .expect("run POSIX mkfifo for the owned browser fixture");
        assert!(
            created.status.success(),
            "mkfifo fixture failed: {}",
            String::from_utf8_lossy(&created.stderr)
        );
        let keeper = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        (path, keeper)
    };
    let (fifo, keeper) = pipe("child-exit.fifo");
    let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
    let (gate_setup, gate_wait, gate) = if defer_consumer {
        let (path, release) = pipe("consumer-start.fifo");
        (
            format!("exec 3< {}\n", quote(path.to_str().unwrap())),
            "IFS= read -r fixture_release <&3\n",
            Some(release),
        )
    } else {
        (String::new(), "", None)
    };
    // The open writer keeps cat blocked; dropping it on Browser.close produces
    // EOF. No sleeps, subprocess polling, or real browser are involved.
    *fixture.state.close_hook.lock().unwrap() = Some(Box::new(move || {
        drop(keeper);
        if let Some(mut gate) = gate {
            // Deterministically resume the final consumer only after its last
            // writer has gone, reproducing immediate-close launch scheduling.
            gate.write_all(b"continue\n").unwrap();
        }
    }));
    let executable = root.join("browser-fixture");
    // Open the shutdown reader before readiness. A reader opened only after
    // Browser.close loses its writer and blocks in open instead of seeing EOF.
    std::fs::write(
        &executable,
        format!(
            "#!/bin/sh\nexec < {}\n{gate_setup}printf 'DevTools listening on %s\\n' {} >&2\n{gate_wait}exec cat\n",
            quote(fifo.to_str().unwrap()),
            quote(&fixture.endpoint)
        ),
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    executable
}

#[cfg(unix)]
#[test]
fn managed_descendants_retain_process_and_drop_waits_for_reaping() {
    let fixture = Fixture::start();
    let root = owned_root();
    let executable = owned_fake_browser(&fixture, root.path());
    let (events, mut received) = tokio::sync::broadcast::channel(8);
    let mut request = LaunchRequest::new(executable, root.path().join("sessions"));
    request.lifecycle = Some(events);
    request.shutdown_timeout = Duration::from_secs(1);
    let managed = blocking::launch(request).unwrap();
    let profile = managed.receipt().profile.clone();
    let page = managed.context().new_page().unwrap();
    drop(managed);
    assert!(ProfileLease::acquire(&profile).is_err());
    assert_eq!(page.evaluate("true").unwrap(), true);
    drop(page);
    assert!(
        !profile.exists(),
        "last synchronous descendant must wait for child reaping and cleanup"
    );
    let mut stopped = None;
    while let Ok(event) = received.try_recv() {
        if let ProcessEvent::Stopped { .. } = event {
            stopped = Some(event);
        }
    }
    assert!(
        matches!(
            &stopped,
            Some(ProcessEvent::Stopped {
                forced: false,
                temporary_profile_removed: true,
                ..
            })
        ),
        "{stopped:?}"
    );
}

#[cfg(unix)]
#[test]
fn managed_explicit_close_returns_the_real_shutdown_receipt() {
    let fixture = Fixture::start();
    let root = owned_root();
    let executable = owned_fake_browser(&fixture, root.path());
    let managed = blocking::ManagedBrowser::launch(LaunchRequest::new(
        executable,
        root.path().join("sessions"),
    ))
    .unwrap();
    let profile = managed.receipt().profile.clone();
    let receipt = managed.close_with_report().unwrap();
    assert!(
        receipt.exited_successfully && !receipt.forced && receipt.temporary_profile_removed,
        "{receipt:?}"
    );
    assert!(!profile.exists());
    assert!(matches!(managed.close(), Err(BlockingError::Closed)));
}

#[cfg(unix)]
#[test]
fn immediate_close_before_consumer_exec_exits_without_forced_termination() {
    let fixture = Fixture::start();
    let root = owned_root();
    let executable = owned_fake_browser_with_deferred_consumer(&fixture, root.path(), true);
    let mut request = LaunchRequest::new(executable, root.path().join("sessions"));
    request.shutdown_timeout = Duration::from_secs(1);
    let managed = blocking::launch(request).unwrap();
    let profile = managed.receipt().profile.clone();
    let receipt = managed.close_with_report().unwrap();
    assert!(
        receipt.exited_successfully && !receipt.forced && receipt.temporary_profile_removed,
        "{receipt:?}"
    );
    assert!(!profile.exists());
}

#[cfg(unix)]
#[test]
fn unverified_profile_cleanup_is_reported_without_hanging_or_erasing_replacement() {
    let fixture = Fixture::start();
    let root = owned_root();
    let executable = owned_fake_browser(&fixture, root.path());
    let managed =
        blocking::launch(LaunchRequest::new(executable, root.path().join("sessions"))).unwrap();
    let profile = managed.receipt().profile.clone();
    let preserved = root.path().join("preserved-profile");
    std::fs::rename(&profile, &preserved).unwrap();
    std::fs::write(&profile, b"replacement-must-survive").unwrap();
    let error = managed.close_with_report().unwrap_err();
    assert!(matches!(error, BlockingError::Runtime(ref error) if error.cleanup_unverified()));
    drop(managed);
    assert_eq!(
        std::fs::read(&profile).unwrap(),
        b"replacement-must-survive"
    );
    assert!(preserved.is_dir());
    assert!(ProfileLease::acquire(&preserved).is_ok());
}

#[cfg(unix)]
#[test]
fn cooperative_launch_cancellation_finishes_cleanup_before_returning() {
    use std::os::unix::fs::PermissionsExt;
    let root = owned_root();
    let executable = root.path().join("waiting-fixture");
    std::fs::write(&executable, "#!/bin/sh\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let (lifecycle, mut observed) = tokio::sync::broadcast::channel(8);
    let (events_tx, events_rx) = mpsc::channel();
    let observer = thread::spawn(move || {
        while let Ok(event) = observed.blocking_recv() {
            let terminal = matches!(event, ProcessEvent::Stopped { .. });
            events_tx.send(event).unwrap();
            if terminal {
                break;
            }
        }
    });
    let mut request = LaunchRequest::new(executable, root.path().join("sessions"));
    request.lifecycle = Some(lifecycle);
    request.cancellation = Some(cancelled);
    let launch = thread::spawn(move || blocking::launch(request));
    let profile = match events_rx.recv_timeout(Duration::from_secs(5)).unwrap() {
        ProcessEvent::Spawned { profile, .. } => profile,
        _ => panic!("spawn event expected"),
    };
    cancel.send_replace(true);
    assert!(matches!(
        launch.join().unwrap(),
        Err(BlockingError::Runtime(RuntimeError::Cancelled))
    ));
    assert!(!profile.exists());
    assert!(matches!(
        events_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        ProcessEvent::Stopped {
            temporary_profile_removed: true,
            ..
        }
    ));
    observer.join().unwrap();
}

#[test]
#[ignore = "requires explicit NOXVIOLA_TEST_BROWSER; real synchronous browser acceptance"]
fn real_browser_synchronous_storage_screenshot_and_explicit_close() {
    let root = owned_root();
    let executable = std::env::var_os("NOXVIOLA_TEST_BROWSER")
        .expect("set NOXVIOLA_TEST_BROWSER for this real-browser gate");
    let mut request = LaunchRequest::new(PathBuf::from(executable), root.path().join("sessions"));
    request.options.sandbox = false;
    let browser = blocking::launch(request).unwrap();
    let profile = browser.receipt().profile.clone();
    let page = browser.context().new_page().unwrap();
    page.goto("data:text/html,<title>Blocking Rust acceptance</title><h1 id='ready'>Ready</h1>")
        .unwrap();
    assert_eq!(page.title().unwrap(), "Blocking Rust acceptance");
    assert_eq!(
        page.locator("#ready").text_content().unwrap().as_deref(),
        Some("Ready")
    );
    assert_eq!(page.evaluate("6 * 7").unwrap(), 42);
    let screenshot = page.screenshot(Default::default()).unwrap();
    assert!(screenshot.starts_with(b"\x89PNG\r\n\x1a\n"));
    let cookies =
        vec![json!({"name":"sync-proof","value":"stable","url":"https://example.invalid/"})];
    browser.context().add_cookies(&cookies).unwrap();
    let state = browser.context().storage_state().unwrap();
    assert!(
        state
            .cookies
            .iter()
            .any(|cookie| cookie["name"] == "sync-proof" && cookie["value"] == "stable")
    );
    let path = root.path().join("state.json");
    blocking::write_storage_state(&state, &path).unwrap();
    assert_eq!(blocking::read_storage_state(path).unwrap(), state);
    page.close().unwrap();
    let closed = browser.close_with_report().unwrap();
    assert!(
        closed.exited_successfully && !closed.forced && closed.temporary_profile_removed,
        "synchronous real-browser shutdown receipt: {closed:?}"
    );
    assert!(!profile.exists());
}
