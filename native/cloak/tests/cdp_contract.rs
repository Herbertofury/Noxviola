use futures_util::{SinkExt, StreamExt};
use noxviola_cloak::{
    automation::{
        Browser, ContextOptions, NavigationOptions, ScreenshotOptions, StorageState, Viewport,
        WaitUntil,
    },
    cdp::{CdpClient, CdpError, CdpOptions},
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Notify, oneshot},
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

type Socket = WebSocketStream<TcpStream>;

async fn listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "ws://{}/devtools/browser/test",
        listener.local_addr().unwrap()
    );
    (listener, url)
}

async fn request(socket: &mut Socket) -> Value {
    loop {
        match socket.next().await.unwrap().unwrap() {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Ping(value) => socket.send(Message::Pong(value)).await.unwrap(),
            _ => {}
        }
    }
}

async fn reply(socket: &mut Socket, id: &Value, result: Value) {
    socket
        .send(Message::Text(
            json!({"id": id, "result": result}).to_string().into(),
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn late_vendor_license_denial_overrides_success_and_preserves_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let guard = noxviola_cloak::engine::LicenseGuard::create(root.path()).unwrap();
    let status = guard.status_file().to_owned();
    let (listener, endpoint) = listener().await;
    let wire = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        let command = request(&mut socket).await;
        assert_eq!(command["method"], "Runtime.evaluate");
        std::fs::write(&status, "77").unwrap();
        reply(&mut socket, &command["id"], json!({"value": true})).await;
        let cleanup = request(&mut socket).await;
        assert_eq!(
            cleanup["method"], "Target.closeTarget",
            "denied application commands must never reach the engine"
        );
        reply(&mut socket, &cleanup["id"], json!({"success": true})).await;
        let _ = socket.next().await;
    });
    let client = CdpClient::connect(&endpoint, CdpOptions::default())
        .await
        .unwrap();
    client.set_license_guard(guard);
    assert!(matches!(
        client.execute("Runtime.evaluate", json!({}), None).await,
        Err(CdpError::License(_))
    ));
    assert!(matches!(
        client
            .execute("Page.navigate", json!({"url": "about:blank"}), None)
            .await,
        Err(CdpError::License(_))
    ));
    client
        .execute("Target.closeTarget", json!({"targetId": "owned"}), None)
        .await
        .unwrap();
    assert_eq!(client.pending_count(), 0);
    client.close();
    wire.await.unwrap();
}

#[tokio::test]
async fn late_vendor_license_denial_is_retained_when_transport_reports_an_error() {
    let root = tempfile::tempdir().unwrap();
    let guard = noxviola_cloak::engine::LicenseGuard::create(root.path()).unwrap();
    let status = guard.status_file().to_owned();
    let (listener, endpoint) = listener().await;
    let wire = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        let _ = request(&mut socket).await;
        std::fs::write(status, "78").unwrap();
        socket.close(None).await.unwrap();
    });
    let client = CdpClient::connect(&endpoint, CdpOptions::default())
        .await
        .unwrap();
    client.set_license_guard(guard);
    assert!(matches!(
        client.execute("Runtime.evaluate", json!({}), None).await,
        Err(CdpError::License(_))
    ));
    wire.await.unwrap();
}

#[tokio::test]
async fn native_locator_files_chords_and_cancelled_waiters_release_owned_resources() {
    use noxviola_cloak::automation::LocatorState;
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("payload.txt");
    std::fs::write(&file, "owned fixture").unwrap();
    let (listener, endpoint) = listener().await;
    let recorded = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let log = recorded.clone();
    let (observed, mut commands) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let wire = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        loop {
            let Some(Ok(Message::Text(text))) = socket.next().await else {
                break;
            };
            let command: Value = serde_json::from_str(&text).unwrap();
            log.lock().unwrap().push(command.clone());
            let _ = observed.send(command.clone());
            let result = match command["method"].as_str().unwrap() {
                "Target.createTarget" => json!({"targetId": "page"}),
                "Target.attachToTarget" => json!({"sessionId": "page-session"}),
                "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": "frame"}}}),
                "Page.createIsolatedWorld" => json!({"executionContextId": 7}),
                "Runtime.evaluate" if command["params"]["returnByValue"] == false => {
                    json!({"result": {"type": "object", "subtype": "node", "objectId": "owned-file-input"}})
                }
                "Runtime.evaluate" => {
                    let expression = command["params"]["expression"].as_str().unwrap();
                    if expression.starts_with("new Promise(") {
                        continue;
                    }
                    let value = if expression.contains("return {x,y}") {
                        json!({"x":12,"y":34})
                    } else {
                        json!(true)
                    };
                    json!({"result": {"type": "object", "value": value}})
                }
                "DOM.setFileInputFiles" => {
                    socket.send(Message::Text(json!({"id": command["id"], "error": {"code": -32000, "message": "fixture rejected file selection"}}).to_string().into())).await.unwrap();
                    continue;
                }
                _ => json!({}),
            };
            reply(&mut socket, &command["id"], result).await;
        }
    });
    let browser = Browser::connect(&endpoint).await.unwrap();
    let context = browser.default_context(Default::default()).await.unwrap();
    let page = context.new_page().await.unwrap();
    page.press("Control+A").await.unwrap();
    page.locator("#input").clear().await.unwrap();
    page.locator("button").first().hover().await.unwrap();
    page.locator("button").first().dblclick().await.unwrap();
    page.locator("button")
        .dispatch_event("nox-fixture", json!({"detail": 7}))
        .await
        .unwrap();
    page.locator("#json-arg")
        .evaluate(
            "(element, argument) => argument",
            json!({"__proto__": {"preserved": true}, "nested": {"__proto__": "data"}}),
        )
        .await
        .unwrap();
    assert!(page.press("Control+Control+A").await.is_err());
    assert!(
        page.locator("#file")
            .set_input_files(std::slice::from_ref(&file))
            .await
            .is_err()
    );
    page.locator("#file").set_input_files(&[]).await.unwrap();
    let pending = page
        .locator(".group")
        .filter_text("selected", false)
        .last()
        .locator("button")
        .first();
    let wait = tokio::spawn(async move {
        pending
            .wait_for(LocatorState::Visible, Duration::from_secs(10))
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let command = commands.recv().await.unwrap();
            if command["method"] == "Runtime.evaluate"
                && command["params"]["expression"]
                    .as_str()
                    .is_some_and(|value| value.starts_with("new Promise("))
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    wait.abort();
    assert!(wait.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let command = commands.recv().await.unwrap();
            if command["method"] == "Runtime.evaluate"
                && command["params"]["expression"]
                    .as_str()
                    .is_some_and(|value| {
                        value.starts_with("globalThis[Symbol.for('noxviola.locator.waits')]")
                    })
            {
                assert_eq!(command["params"]["contextId"], 7);
                break;
            }
        }
    })
    .await
    .unwrap();
    browser.version().await.unwrap();
    {
        let commands = recorded.lock().unwrap();
        assert!(
            commands
                .iter()
                .filter(|command| command["method"] == "Target.createTarget")
                .all(|command| command["params"]["background"] == false),
            "public pages must be foreground targets so Chromium can acknowledge compositor-dependent input"
        );
        assert!(commands.iter().any(|command| command["method"]
            == "Emulation.setFocusEmulationEnabled"
            && command["params"]["enabled"] == true));
        let keys: Vec<_> = commands
            .iter()
            .filter(|command| command["method"] == "Input.dispatchKeyEvent")
            .collect();
        assert_eq!(
            keys.iter()
                .map(|command| command["params"]["code"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "ControlLeft",
                "KeyA",
                "KeyA",
                "ControlLeft",
                "Backspace",
                "Backspace"
            ]
        );
        assert_eq!(
            keys[..4]
                .iter()
                .map(|command| command["params"]["modifiers"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [2, 2, 2, 0]
        );
        assert!(
            !commands
                .iter()
                .any(|command| command["method"] == "Input.insertText"),
            "empty fill must send a real deletion key"
        );
        let clicks: Vec<_> = commands
            .iter()
            .filter(|command| {
                command["method"] == "Input.dispatchMouseEvent"
                    && matches!(
                        command["params"]["type"].as_str(),
                        Some("mousePressed" | "mouseReleased")
                    )
            })
            .collect();
        assert_eq!(
            clicks
                .iter()
                .map(|command| command["params"]["clickCount"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [1, 1, 2, 2],
            "double click requires two balanced clicks with increasing counts"
        );
        let selected = commands
            .iter()
            .position(|command| command["method"] == "DOM.setFileInputFiles")
            .unwrap();
        let released = commands
            .iter()
            .position(|command| command["method"] == "Runtime.releaseObject")
            .unwrap();
        assert!(selected < released);
        assert_eq!(commands[released]["params"]["objectId"], "owned-file-input");
        assert_eq!(
            commands[selected]["params"]["files"][0],
            file.canonicalize().unwrap().to_str().unwrap()
        );
        assert_eq!(
            commands
                .iter()
                .filter(|command| command["method"] == "DOM.setFileInputFiles")
                .count(),
            1,
            "empty selection must use the browser DOM operation because Chromium can ignore an empty native path list"
        );
        assert!(commands.iter().any(|command| {
            command["method"] == "Runtime.evaluate"
                && command["params"]["expression"]
                    .as_str()
                    .is_some_and(|expression| {
                        expression.contains("element.files = new DataTransfer().files")
                            && expression.contains("new Event('input'")
                            && expression.contains("new Event('change'")
                    })
        }));
        if let Some(path) = std::env::var_os("NOXVIOLA_SCRIPT_EVIDENCE") {
            let scripts: Vec<_> = commands
                .iter()
                .filter_map(|command| command["params"]["expression"].as_str())
                .collect();
            std::fs::write(path, serde_json::to_vec(&scripts).unwrap()).unwrap();
        }
    }
    assert_eq!(browser.client().pending_count(), 0);
    page.close().await.unwrap();
    browser.disconnect();
    wire.await.unwrap();
}

#[tokio::test]
#[ignore = "requires NOXVIOLA_TEST_BROWSER; real native locator, keyboard, file and DOM-wait acceptance"]
async fn real_browser_locator_chains_file_inputs_shortcuts_and_state_waits() {
    use noxviola_cloak::{
        automation::LocatorState,
        runtime::{self, LaunchRequest},
    };
    let executable =
        std::env::var_os("NOXVIOLA_TEST_BROWSER").expect("NOXVIOLA_TEST_BROWSER required");
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let payload = root.path().join("upload.txt");
    std::fs::write(&payload, "native upload contents").unwrap();
    let mut launch = LaunchRequest::new(executable, root.path().join("runtime"));
    if std::env::var_os("NOXVIOLA_TEST_NO_SANDBOX").is_some() {
        launch.options.sandbox = false;
    }
    launch.options.context.viewport = Some(noxviola_cloak::config::Viewport {
        width: 800,
        height: 600,
    });
    let managed = runtime::launch(launch).await.unwrap();
    let page = managed.context().new_page().await.unwrap();
    page.set_content(r#"<!doctype html><html><body>
        <label for="field">Text field</label><input id="field"><input id="date" type="date">
        <input id="locked" disabled><input id="checkbox" type="checkbox"><input id="files" type="file" multiple>
        <section class="group"><button>skip</button></section><section class="group"><button id="one">target one</button></section><section class="group"><button id="two">target two</button></section>
        <div id="late" style="display:none">ready</div>
    </body></html>"#).await.unwrap();
    page.evaluate("window.clicks=[]; window.doubles=[]; window.pageValue=9; document.querySelector('#two').addEventListener('click', e=>clicks.push(e.detail)); document.querySelector('#two').addEventListener('dblclick', e=>doubles.push(e.isTrusted)); document.querySelector('#two').addEventListener('nox-fixture', e=>window.custom={detail:e.detail,trusted:e.isTrusted}); true").await.unwrap();
    let groups = page.locator(".group");
    assert_eq!(groups.count().await.unwrap(), 3);
    assert_eq!(groups.all().await.unwrap().len(), 3);
    assert_eq!(
        groups
            .filter_text("target two", true)
            .count()
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        groups.all_text_contents().await.unwrap(),
        ["skip", "target one", "target two"]
    );
    assert_eq!(
        groups
            .evaluate_all("(elements, amount) => elements.length + amount", json!(4))
            .await
            .unwrap(),
        7
    );
    let button = groups
        .filter_text("target", false)
        .last()
        .locator("button")
        .first();
    assert_eq!(
        button.attribute("id").await.unwrap().as_deref(),
        Some("two")
    );
    assert_eq!(button.inner_text().await.unwrap(), "target two");
    assert_eq!(
        button
            .evaluate(
                "(element, amount) => element.textContent + ':' + (window.pageValue + amount)",
                json!(1)
            )
            .await
            .unwrap(),
        "target two:10"
    );
    let argument = json!({"__proto__": {"preserved": true}, "nested": {"__proto__": "data"}});
    assert_eq!(
        button
            .evaluate("(element, argument) => argument", argument.clone())
            .await
            .unwrap(),
        argument
    );
    let bounds = button.bounding_box().await.unwrap().unwrap();
    assert!(bounds.width > 0.0 && bounds.height > 0.0);
    button.scroll_into_view().await.unwrap();
    button.hover().await.unwrap();
    button.dblclick().await.unwrap();
    assert_eq!(page.evaluate("window.clicks").await.unwrap(), json!([1, 2]));
    assert_eq!(
        page.evaluate("window.doubles").await.unwrap(),
        json!([true])
    );
    button
        .dispatch_event("nox-fixture", json!({"detail": {"value": 7}}))
        .await
        .unwrap();
    assert_eq!(
        page.evaluate("window.custom").await.unwrap(),
        json!({"detail":{"value":7},"trusted":false})
    );
    button.select_text().await.unwrap();
    assert_eq!(
        page.evaluate("getSelection().toString()").await.unwrap(),
        "target two"
    );
    assert!(button.is_visible().await.unwrap());
    assert!(button.is_enabled().await.unwrap());
    assert!(page.locator("#locked").is_disabled().await.unwrap());
    assert!(!page.locator("#checkbox").is_editable().await.unwrap());
    let field = page.locator("#field");
    assert!(field.is_editable().await.unwrap());
    page.locator("label").fill("label resolved").await.unwrap();
    assert_eq!(field.input_value().await.unwrap(), "label resolved");
    field.press("ControlOrMeta+A").await.unwrap();
    page.insert_text("replaced").await.unwrap();
    assert_eq!(field.input_value().await.unwrap(), "replaced");
    field.clear().await.unwrap();
    assert_eq!(field.input_value().await.unwrap(), "");
    field.focus().await.unwrap();
    assert_eq!(
        page.evaluate("document.activeElement.id").await.unwrap(),
        "field"
    );
    assert!(
        page.locator("#locked").press("A").await.is_err(),
        "disabled controls must not send keys into the previously focused input"
    );
    assert_eq!(field.input_value().await.unwrap(), "");
    field.blur().await.unwrap();
    assert_ne!(
        page.evaluate("document.activeElement.id").await.unwrap(),
        "field"
    );
    page.locator("#date").fill("2026-11-29").await.unwrap();
    assert_eq!(
        page.locator("#date").input_value().await.unwrap(),
        "2026-11-29"
    );
    page.locator("#checkbox").set_checked(true).await.unwrap();
    assert!(page.locator("#checkbox").is_checked().await.unwrap());
    let files = page.locator("#files");
    files
        .set_input_files(std::slice::from_ref(&payload))
        .await
        .unwrap();
    assert_eq!(
        files
            .evaluate("element => element.files[0].text()", Value::Null)
            .await
            .unwrap(),
        "native upload contents"
    );
    page.evaluate("window.fileChanges=[]; for(const type of ['input','change']) document.querySelector('#files').addEventListener(type,event=>fileChanges.push([event.type,event.target.files.length]));").await.unwrap();
    files.set_input_files(&[]).await.unwrap();
    assert_eq!(
        files
            .evaluate("element => element.files.length", Value::Null)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        page.evaluate("window.fileChanges").await.unwrap(),
        json!([["input", 0], ["change", 0]])
    );
    let late = page.locator("#late");
    assert!(late.is_hidden().await.unwrap());
    let (waiting, changed) = tokio::join!(
        late.wait_for(LocatorState::Visible, Duration::from_secs(3)),
        page.evaluate("document.querySelector('#late').style.display='block'; true")
    );
    waiting.unwrap();
    changed.unwrap();
    let (waiting, changed) = tokio::join!(
        late.wait_for(LocatorState::Detached, Duration::from_secs(3)),
        page.evaluate("document.querySelector('#late').remove(); true")
    );
    waiting.unwrap();
    changed.unwrap();
    assert!(late.is_hidden().await.unwrap());
    assert!(
        groups
            .wait_for(LocatorState::Visible, Duration::from_secs(1))
            .await
            .is_err(),
        "strict locator waits must reject ambiguous matches"
    );
    assert!(page.input_status().await.held_keys.is_empty());
    page.close().await.unwrap();
    managed.close().await.unwrap();
}

#[tokio::test]
async fn concurrent_replies_route_by_id_and_preserve_session() {
    let (listener, endpoint) = listener().await;
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        let first = request(&mut socket).await;
        let second = request(&mut socket).await;
        assert_eq!(first["sessionId"], "page-one");
        assert_eq!(second["sessionId"], "page-two");
        reply(
            &mut socket,
            &second["id"],
            json!({"value": second["params"]["value"]}),
        )
        .await;
        reply(
            &mut socket,
            &first["id"],
            json!({"value": first["params"]["value"]}),
        )
        .await;
        let _ = socket.next().await;
    });
    let client = CdpClient::connect(&endpoint, CdpOptions::default())
        .await
        .unwrap();
    let (one, two) = tokio::join!(
        client.execute("Runtime.evaluate", json!({"value": 1}), Some("page-one")),
        client.execute("Runtime.evaluate", json!({"value": 2}), Some("page-two")),
    );
    assert_eq!(one.unwrap(), json!({"value": 1}));
    assert_eq!(two.unwrap(), json!({"value": 2}));
    assert_eq!(client.pending_count(), 0);
    client.close();
    server.await.unwrap();
}

#[tokio::test]
#[allow(clippy::result_large_err)] // tungstenite fixes the upgrade callback's error type.
async fn gateway_authentication_uses_a_redacted_upgrade_header() {
    let (listener, endpoint) = listener().await;
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_hdr_async(
            tcp,
            |request: &tokio_tungstenite::tungstenite::handshake::server::Request, response| {
                assert_eq!(
                    request.headers()["authorization"],
                    "Bearer private-gateway-token"
                );
                assert!(!request.uri().to_string().contains("private-gateway-token"));
                Ok(response)
            },
        )
        .await
        .unwrap();
        let _ = socket.next().await;
    });
    let options = CdpOptions {
        bearer_token: Some("private-gateway-token".into()),
        ..CdpOptions::default()
    };
    assert!(!format!("{options:?}").contains("private-gateway-token"));
    let client = CdpClient::connect(&endpoint, options).await.unwrap();
    client.close();
    server.await.unwrap();
}

#[tokio::test]
async fn protocol_errors_retain_method_code_and_message() {
    let (listener, endpoint) = listener().await;
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        let request = request(&mut socket).await;
        socket.send(Message::Text(json!({"id": request["id"], "error": {"code": -32601, "message": "Method not found", "data": "test"}}).to_string().into())).await.unwrap();
        let _ = socket.next().await;
    });
    let client = CdpClient::connect(&endpoint, CdpOptions::default())
        .await
        .unwrap();
    let error = client
        .execute("Missing.method", json!({}), None)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        CdpError::Protocol {
            method: "Missing.method".into(),
            code: -32601,
            message: "Method not found".into(),
            data: Some(json!("test"))
        }
    );
    client.close();
    server.await.unwrap();
}

#[tokio::test]
async fn web_permission_names_map_to_engine_permissions_in_the_selected_context() {
    let (listener, endpoint) = listener().await;
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        let create = request(&mut socket).await;
        assert_eq!(create["method"], "Target.createBrowserContext");
        reply(
            &mut socket,
            &create["id"],
            json!({"browserContextId": "isolated"}),
        )
        .await;
        let permissions = request(&mut socket).await;
        assert_eq!(permissions["method"], "Browser.grantPermissions");
        assert_eq!(permissions["params"]["browserContextId"], "isolated");
        assert_eq!(
            permissions["params"]["permissions"],
            json!([
                "audioCapture",
                "clipboardReadWrite",
                "localNetwork",
                "localNetworkAccess",
                "loopbackNetwork",
                "videoCapture"
            ])
        );
        reply(&mut socket, &permissions["id"], json!({})).await;
        let close = request(&mut socket).await;
        assert_eq!(close["method"], "Target.disposeBrowserContext");
        reply(&mut socket, &close["id"], json!({})).await;
        let _ = socket.next().await;
    });
    let client = CdpClient::connect(&endpoint, CdpOptions::default())
        .await
        .unwrap();
    let browser = Browser::from_client(client.clone());
    let context = browser
        .new_context(ContextOptions {
            permissions: vec![
                "camera".into(),
                "microphone".into(),
                "clipboard-read".into(),
                "local-network-access".into(),
            ],
            ..ContextOptions::default()
        })
        .await
        .unwrap();
    context.close().await.unwrap();
    client.close();
    server.await.unwrap();
}

#[tokio::test]
async fn timeout_cleans_pending_and_late_reply_does_not_poison_next_command() {
    let (listener, endpoint) = listener().await;
    let (received_tx, received_rx) = oneshot::channel();
    let release = Arc::new(Notify::new());
    let release_server = release.clone();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        let first = request(&mut socket).await;
        received_tx.send(()).unwrap();
        release_server.notified().await;
        reply(&mut socket, &first["id"], json!({"late": true})).await;
        let next = request(&mut socket).await;
        reply(&mut socket, &next["id"], json!({"ok": true})).await;
        let _ = socket.next().await;
    });
    let client = CdpClient::connect(&endpoint, CdpOptions::default())
        .await
        .unwrap();
    let clone = client.clone();
    let task = tokio::spawn(async move {
        clone
            .execute_with_timeout("Slow.command", json!({}), None, Duration::from_millis(40))
            .await
    });
    received_rx.await.unwrap();
    assert!(matches!(task.await.unwrap(), Err(CdpError::Timeout { .. })));
    assert_eq!(client.pending_count(), 0);
    release.notify_one();
    assert_eq!(
        client
            .execute("Next.command", json!({}), None)
            .await
            .unwrap(),
        json!({"ok": true})
    );
    client.close();
    server.await.unwrap();
}

#[tokio::test]
async fn cancelling_a_request_releases_pending_entry_and_capacity() {
    let (listener, endpoint) = listener().await;
    let (received_tx, received_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        let _ = request(&mut socket).await;
        received_tx.send(()).unwrap();
        let next = request(&mut socket).await;
        reply(&mut socket, &next["id"], json!({"ok": true})).await;
        let _ = socket.next().await;
    });
    let options = CdpOptions {
        in_flight_capacity: 1,
        ..CdpOptions::default()
    };
    let client = CdpClient::connect(&endpoint, options).await.unwrap();
    let clone = client.clone();
    let task =
        tokio::spawn(async move { clone.execute("Cancelled.command", json!({}), None).await });
    received_rx.await.unwrap();
    assert_eq!(client.pending_count(), 1);
    task.abort();
    let _ = task.await;
    assert_eq!(client.pending_count(), 0);
    assert_eq!(
        client
            .execute("Next.command", json!({}), None)
            .await
            .unwrap(),
        json!({"ok": true})
    );
    client.close();
    server.await.unwrap();
}

#[tokio::test]
async fn cancelled_context_close_remains_retryable_until_disposal_is_acknowledged() {
    let (listener, endpoint) = listener().await;
    let (received_tx, received_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        let create = request(&mut socket).await;
        reply(
            &mut socket,
            &create["id"],
            json!({"browserContextId": "context"}),
        )
        .await;
        let first = request(&mut socket).await;
        assert_eq!(first["method"], "Target.disposeBrowserContext");
        received_tx.send(()).unwrap();
        let retry = request(&mut socket).await;
        assert_eq!(
            retry["method"], "Target.disposeBrowserContext",
            "a cancelled close must not report local success without a retry"
        );
        assert_ne!(retry["id"], first["id"]);
        reply(&mut socket, &retry["id"], json!({})).await;
        let barrier = request(&mut socket).await;
        assert_eq!(
            barrier["method"], "Test.barrier",
            "confirmed close should be idempotent"
        );
        reply(&mut socket, &barrier["id"], json!({})).await;
        let _ = socket.next().await;
    });
    let client = CdpClient::connect(&endpoint, CdpOptions::default())
        .await
        .unwrap();
    let context = Browser::from_client(client.clone())
        .new_context(ContextOptions::default())
        .await
        .unwrap();
    let closing = context.clone();
    let task = tokio::spawn(async move { closing.close().await });
    received_rx.await.unwrap();
    task.abort();
    let _ = task.await;
    tokio::time::timeout(Duration::from_secs(2), context.close())
        .await
        .unwrap()
        .unwrap();
    context.close().await.unwrap();
    client
        .execute("Test.barrier", json!({}), None)
        .await
        .unwrap();
    client.close();
    server.await.unwrap();
}

#[tokio::test]
async fn cancelled_page_close_remains_retryable_until_target_close_is_acknowledged() {
    let (listener, endpoint) = listener().await;
    let (received_tx, received_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        loop {
            let message = request(&mut socket).await;
            let result = match message["method"].as_str().unwrap() {
                "Target.createTarget" => json!({"targetId": "page"}),
                "Target.attachToTarget" => json!({"sessionId": "session"}),
                "Target.closeTarget" => {
                    received_tx.send(()).unwrap();
                    break;
                }
                _ => json!({}),
            };
            reply(&mut socket, &message["id"], result).await;
        }
        let retry = request(&mut socket).await;
        assert_eq!(
            retry["method"], "Target.closeTarget",
            "a cancelled close must retry the engine operation"
        );
        reply(&mut socket, &retry["id"], json!({"success": true})).await;
        let barrier = request(&mut socket).await;
        assert_eq!(barrier["method"], "Test.barrier");
        reply(&mut socket, &barrier["id"], json!({})).await;
        let _ = socket.next().await;
    });
    let client = CdpClient::connect(&endpoint, CdpOptions::default())
        .await
        .unwrap();
    let context = Browser::from_client(client.clone())
        .default_context(ContextOptions::default())
        .await
        .unwrap();
    let page = context.new_page().await.unwrap();
    let closing = page.clone();
    let task = tokio::spawn(async move { closing.close().await });
    received_rx.await.unwrap();
    task.abort();
    let _ = task.await;
    tokio::time::timeout(Duration::from_secs(2), page.close())
        .await
        .unwrap()
        .unwrap();
    page.close().await.unwrap();
    context.close().await.unwrap();
    client
        .execute("Test.barrier", json!({}), None)
        .await
        .unwrap();
    client.close();
    server.await.unwrap();
}

#[tokio::test]
async fn connection_loss_fails_all_waiters_without_waiting_for_deadlines() {
    let (listener, endpoint) = listener().await;
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        let _ = request(&mut socket).await;
        let _ = request(&mut socket).await;
        socket.close(None).await.unwrap();
    });
    let client = CdpClient::connect(&endpoint, CdpOptions::default())
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            client.execute("One", json!({}), None),
            client.execute("Two", json!({}), None)
        )
    })
    .await
    .unwrap();
    assert!(matches!(result.0, Err(CdpError::Closed)));
    assert!(matches!(result.1, Err(CdpError::Closed)));
    assert_eq!(client.pending_count(), 0);
    server.await.unwrap();
}

#[tokio::test]
async fn event_overflow_is_explicit_and_session_events_are_preserved() {
    let (listener, endpoint) = listener().await;
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        let request = request(&mut socket).await;
        for index in 0..10 {
            socket.send(Message::Text(json!({"method": "Page.test", "sessionId": "session", "params": {"index": index}}).to_string().into())).await.unwrap();
        }
        reply(&mut socket, &request["id"], json!({})).await;
        let _ = socket.next().await;
    });
    let client = CdpClient::connect(
        &endpoint,
        CdpOptions {
            event_capacity: 2,
            ..CdpOptions::default()
        },
    )
    .await
    .unwrap();
    let mut events = client.subscribe();
    client.execute("Emit", json!({}), None).await.unwrap();
    assert!(matches!(events.recv().await, Err(CdpError::EventLagged(8))));
    let event = events.recv().await.unwrap();
    assert_eq!(event.method, "Page.test");
    assert_eq!(event.session_id.as_deref(), Some("session"));
    assert_eq!(event.params["index"], 8);
    client.close();
    assert_eq!(events.recv().await.unwrap_err(), CdpError::Closed);
    server.await.unwrap();
}

#[tokio::test]
async fn invalid_json_terminates_connection_and_pending_requests() {
    let (listener, endpoint) = listener().await;
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        let _ = request(&mut socket).await;
        socket.send(Message::Text("not JSON".into())).await.unwrap();
        let _ = socket.next().await;
    });
    let client = CdpClient::connect(&endpoint, CdpOptions::default())
        .await
        .unwrap();
    assert!(matches!(
        client.execute("Command", json!({}), None).await,
        Err(CdpError::InvalidResponse(_))
    ));
    assert!(client.is_closed());
    server.await.unwrap();
}

#[tokio::test]
async fn last_client_drop_closes_transport_instead_of_leaking_reader_task() {
    let (listener, endpoint) = listener().await;
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
    });
    let client = CdpClient::connect(&endpoint, CdpOptions::default())
        .await
        .unwrap();
    drop(client);
    let closed = server.await.unwrap();
    assert!(
        closed.is_none()
            || matches!(closed, Some(Ok(Message::Close(_))))
            || matches!(closed, Some(Err(_)))
    );
}

#[test]
fn options_reject_incoherent_metrics_and_leaking_proxy_credentials() {
    let options = ContextOptions {
        viewport: Some(Viewport {
            width: 0,
            height: 600,
            device_scale_factor: 1.0,
            mobile: false,
        }),
        ..ContextOptions::default()
    };
    assert!(options.validate().is_err());
    let options = ContextOptions {
        proxy_server: Some("http://private:password@localhost:8080".into()),
        ..ContextOptions::default()
    };
    assert!(options.validate().is_err());
    let options = ContextOptions {
        extra_http_headers: [("X-Test".into(), "x\r\nInjected: yes".into())].into(),
        ..ContextOptions::default()
    };
    assert!(options.validate().is_err());
}

#[tokio::test]
async fn storage_state_writes_atomically_and_redacts_debug() {
    let directory = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let path = directory.path().join("state.json");
    let state: StorageState = serde_json::from_value(json!({"cookies": [{"name": "session", "value": "private-token", "domain": "example.test", "path": "/"}], "origins": [{"origin": "https://example.test", "localStorage": [{"name": "token", "value": "private-value"}]}]})).unwrap();
    state.write(&path).await.unwrap();
    assert_eq!(StorageState::read(&path).await.unwrap(), state);
    assert!(!format!("{state:?}").contains("private"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
            0
        );
        let link = directory.path().join("link.json");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(state.write(&link).await.is_err());
        assert_eq!(StorageState::read(&path).await.unwrap(), state);
    }
}

/// Actual browser acceptance: deliberately opt-in and always uses a disposable
/// profile and loopback fixture. This qualifies Rust CDP behavior only; it is
/// not evidence of a Rust renderer or source-level stealth/fingerprint parity.
#[tokio::test]
#[ignore = "set NOXVIOLA_TEST_BROWSER to a browser executable; optionally NOXVIOLA_TEST_NO_SANDBOX=1 for a sandboxed CI host"]
async fn real_browser_context_storage_input_and_capture() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let executable =
        std::env::var_os("NOXVIOLA_TEST_BROWSER").expect("NOXVIOLA_TEST_BROWSER is required");
    let profile = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let mut command = tokio::process::Command::new(executable);
    command.args([
        "--headless=new",
        "--remote-debugging-port=0",
        "--remote-debugging-address=127.0.0.1",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--disable-dev-shm-usage",
    ]);
    command.arg(format!("--user-data-dir={}", profile.path().display()));
    if std::env::var_os("NOXVIOLA_TEST_NO_SANDBOX").is_some() {
        command.arg("--no-sandbox");
    }
    command
        .arg("about:blank")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut process = command.spawn().unwrap();
    let stderr = process.stderr.take().unwrap();
    let mut lines = BufReader::new(stderr).lines();
    let endpoint = tokio::time::timeout(Duration::from_secs(20), async {
        let mut diagnostics = Vec::new();
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(endpoint) = line.strip_prefix("DevTools listening on ") {
                return endpoint.to_owned();
            }
            diagnostics.push(line);
        }
        panic!(
            "browser exited before announcing CDP endpoint: {}",
            diagnostics.join("\n")
        );
    })
    .await
    .unwrap();
    let stderr_task =
        tokio::spawn(async move { while lines.next_line().await.ok().flatten().is_some() {} });
    let fixture = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", fixture.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = fixture.accept().await.unwrap();
            tokio::spawn(async move {
                let mut received = Vec::new();
                let mut bytes = [0; 4096];
                loop {
                    let count = stream.read(&mut bytes).await.unwrap();
                    if count == 0 {
                        return;
                    }
                    received.extend_from_slice(&bytes[..count]);
                    if received.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let html = "<!doctype html><title>Rust automation fixture</title><style>body{margin:20px}button,input,select{display:block;margin:10px;width:200px;height:35px}</style><input id='name'><input id='agree' type='checkbox'><select id='choice'><option value='a'>A</option><option value='b'>B</option></select><button id='press'>Press</button><script>document.querySelector('#press').onclick=e=>{document.title=e.isTrusted?'Trusted click':'Untrusted click'};</script>";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                    html.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });
    let browser = Browser::connect(&endpoint).await.unwrap();
    let context = browser
        .new_context(ContextOptions {
            viewport: Some(Viewport {
                width: 1000,
                height: 800,
                device_scale_factor: 1.0,
                mobile: false,
            }),
            timezone: Some("America/Denver".into()),
            locale: Some("en-US".into()),
            ..ContextOptions::default()
        })
        .await
        .unwrap();
    let page = context.new_page().await.unwrap();
    page.goto(&format!("{origin}/one")).await.unwrap();
    assert_eq!(page.title().await.unwrap(), "Rust automation fixture");
    assert_eq!(
        page.evaluate("Intl.DateTimeFormat().resolvedOptions().timeZone")
            .await
            .unwrap(),
        "America/Denver"
    );
    page.locator("#name").fill("Rust ✓").await.unwrap();
    assert_eq!(
        page.evaluate("document.querySelector('#name').value")
            .await
            .unwrap(),
        "Rust ✓"
    );
    page.locator("#agree").set_checked(true).await.unwrap();
    assert_eq!(
        page.locator("#choice")
            .select_option(&["b".into()])
            .await
            .unwrap(),
        vec!["b"]
    );
    page.locator("#press").click().await.unwrap();
    assert_eq!(page.title().await.unwrap(), "Trusted click");
    page.evaluate(
        "localStorage.setItem('answer', '42'); document.cookie='session=rust;path=/'; true",
    )
    .await
    .unwrap();
    let screenshot = page
        .screenshot(ScreenshotOptions {
            full_page: true,
            ..ScreenshotOptions::default()
        })
        .await
        .unwrap();
    assert!(screenshot.starts_with(b"\x89PNG\r\n\x1a\n"));
    let pdf = page.pdf(json!({"printBackground": true})).await.unwrap();
    assert!(pdf.starts_with(b"%PDF-"));
    let separate = browser
        .new_context(ContextOptions::default())
        .await
        .unwrap();
    let separate_page = separate.new_page().await.unwrap();
    separate_page.goto(&format!("{origin}/two")).await.unwrap();
    assert_eq!(
        separate_page
            .evaluate("localStorage.getItem('answer')")
            .await
            .unwrap(),
        Value::Null
    );
    assert_eq!(separate_page.evaluate("document.cookie").await.unwrap(), "");
    let state = context.storage_state().await.unwrap();
    assert!(
        state
            .cookies
            .iter()
            .any(|cookie| cookie["name"] == "session" && cookie["value"] == "rust")
    );
    assert!(state.origins.iter().any(|entry| {
        entry.origin == origin
            && entry
                .local_storage
                .iter()
                .any(|item| item.name == "answer" && item.value == "42")
    }));
    let restored = browser
        .new_context(ContextOptions {
            storage_state: Some(state),
            ..ContextOptions::default()
        })
        .await
        .unwrap();
    let restored_page = restored.new_page().await.unwrap();
    restored_page.goto(&format!("{origin}/one")).await.unwrap();
    assert_eq!(
        restored_page
            .evaluate("localStorage.getItem('answer')")
            .await
            .unwrap(),
        "42"
    );
    assert_eq!(
        restored_page
            .evaluate("document.cookie.includes('session=rust')")
            .await
            .unwrap(),
        true
    );
    restored_page
        .evaluate("localStorage.setItem('answer', 'changed'); true")
        .await
        .unwrap();
    restored_page
        .goto_with_options(
            &format!("{origin}/two"),
            NavigationOptions {
                wait_until: WaitUntil::DomContentLoaded,
                ..NavigationOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        restored_page
            .evaluate("localStorage.getItem('answer')")
            .await
            .unwrap(),
        "changed",
        "restored storage must not be replayed over later edits"
    );
    assert!(
        page.evaluate("throw new Error('expected failure')")
            .await
            .is_err()
    );
    context.close().await.unwrap();
    assert!(page.title().await.is_err());
    separate.close().await.unwrap();
    restored.close().await.unwrap();
    browser.close().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), process.wait())
        .await
        .unwrap()
        .unwrap();
    stderr_task.await.unwrap();
    server.abort();
}
