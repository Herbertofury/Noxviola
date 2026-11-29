use noxviola_cloak::{
    profile::ProfileLease,
    runtime::{self, LaunchRequest, ProcessEvent, RuntimeError, TerminationScope},
};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{broadcast, watch},
};

fn root() -> tempfile::TempDir {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.task/test-runtime");
    std::fs::create_dir_all(&path).unwrap();
    tempfile::tempdir_in(std::fs::canonicalize(path).unwrap()).unwrap()
}
fn request(browser: impl Into<PathBuf>, root: &Path) -> LaunchRequest {
    let mut request = LaunchRequest::new(browser, root);
    request.options.sandbox = false;
    request
}
fn real_request(root: &Path) -> LaunchRequest {
    request(
        PathBuf::from(
            std::env::var_os("NOXVIOLA_TEST_BROWSER")
                .expect("NOXVIOLA_TEST_BROWSER required for explicit real runtime tests"),
        ),
        root,
    )
}
async fn stopped(events: &mut broadcast::Receiver<ProcessEvent>) -> ProcessEvent {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let event = events.recv().await.unwrap();
            if matches!(event, ProcessEvent::Stopped { .. }) {
                break event;
            }
        }
    })
    .await
    .expect("process actor did not release ownership")
}
#[cfg(unix)]
fn fixture(root: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = root.join("fixture-browser");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[cfg(unix)]
fn stopped_before_return(events: &mut broadcast::Receiver<ProcessEvent>) -> PathBuf {
    let profile = match events.try_recv().expect("spawn event must already exist") {
        ProcessEvent::Spawned { profile, .. } => profile,
        _ => panic!("expected spawn before stop"),
    };
    assert!(
        matches!(events.try_recv(), Ok(ProcessEvent::Stopped { .. })),
        "launch returned before cleanup was confirmed"
    );
    profile
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
enum DescendantStop {
    Deadline,
    Cooperative,
    Abort,
}

#[cfg(target_os = "linux")]
async fn assert_descendant_stopped(mode: DescendantStop) {
    use tokio::io::AsyncBufReadExt;
    let root = root();
    let fifo = root.path().join("descendant-ready");
    rustix::fs::mkfifoat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
    )
    .unwrap();
    let receiver = tokio::net::unix::pipe::OpenOptions::new()
        .read_write(true)
        .open_receiver(&fifo)
        .unwrap();
    let executable = fixture(
        root.path(),
        &format!(
            "sleep 60 &\ndescendant=$!\nprintf '%s\\n' \"$descendant\" > '{}'\nwait \"$descendant\"",
            fifo.display()
        ),
    );
    let (tx, mut events) = broadcast::channel(8);
    let (cancel, cancelled) = watch::channel(false);
    let mut req = request(executable, root.path());
    req.lifecycle = Some(tx);
    req.cancellation = Some(cancelled);
    req.startup_timeout = if matches!(mode, DescendantStop::Deadline) {
        Duration::from_millis(200)
    } else {
        Duration::from_secs(10)
    };
    let task = tokio::spawn(runtime::launch(req));
    let profile = match events.recv().await.unwrap() {
        ProcessEvent::Spawned { profile, .. } => profile,
        _ => panic!("spawn must be first"),
    };
    let mut pid = String::new();
    tokio::time::timeout(
        Duration::from_secs(2),
        tokio::io::BufReader::new(receiver).read_line(&mut pid),
    )
    .await
    .unwrap()
    .unwrap();
    let pid: u32 = pid.trim().parse().unwrap();
    assert!(ProfileLease::acquire(&profile).is_err());
    match mode {
        DescendantStop::Deadline => {
            let error = task.await.unwrap().err().expect("startup must time out");
            assert!(matches!(error, RuntimeError::StartupTimeout), "{error}");
        }
        DescendantStop::Cooperative => {
            cancel.send_replace(true);
            let error = task.await.unwrap().err().expect("startup must cancel");
            assert!(matches!(error, RuntimeError::Cancelled), "{error}");
        }
        DescendantStop::Abort => {
            task.abort();
            assert!(
                task.await
                    .err()
                    .expect("launch task aborted")
                    .is_cancelled()
            );
        }
    }
    assert!(matches!(
        stopped(&mut events).await,
        ProcessEvent::Stopped {
            forced: true,
            termination_scope: TerminationScope::UnixProcessGroup,
            termination_verified: true,
            temporary_profile_removed: true,
            ..
        }
    ));
    assert!(!profile.exists());
    // An orphan may remain as a zombie until its adopting parent reaps it.
    // A zombie has exited and cannot access or modify the browser profile.
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            let (_, fields) = stat.rsplit_once(") ").unwrap();
            assert!(
                matches!(fields.as_bytes()[0], b'Z' | b'X' | b'x'),
                "descendant is still alive"
            );
        }
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound),
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_startup_deadline_stops_actual_owned_descendant_before_profile_release() {
    assert_descendant_stopped(DescendantStop::Deadline).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_cooperative_cancellation_stops_actual_owned_descendant_before_profile_release() {
    assert_descendant_stopped(DescendantStop::Cooperative).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_dropped_launch_stops_actual_owned_descendant_before_profile_release() {
    assert_descendant_stopped(DescendantStop::Abort).await;
}

#[cfg(unix)]
#[tokio::test]
async fn failed_start_diagnostics_redact_secrets_and_remove_disposable_profile() {
    let root = root();
    let executable = fixture(
        root.path(),
        "printf '%s\\n' 'FATAL socket() failed: Operation not permitted (1)' 'private_user:private_password@proxy.invalid' >&2\nexit 14",
    );
    let (tx, mut events) = broadcast::channel(8);
    let mut req = request(executable, root.path());
    req.lifecycle = Some(tx);
    let error = match runtime::launch(req).await {
        Ok(_) => panic!("fixture unexpectedly launched"),
        Err(error) => error,
    };
    let message = error.to_string();
    assert!(message.contains("EPERM"), "{message}");
    assert!(!message.contains("private_"), "{message}");
    assert!(matches!(
        stopped(&mut events).await,
        ProcessEvent::Stopped {
            temporary_profile_removed: true,
            ..
        }
    ));
    assert_eq!(
        std::fs::read_dir(root.path()).unwrap().count(),
        1,
        "only fixture executable remains"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cancellation_after_spawn_reaps_process_before_releasing_profile() {
    let root = root();
    let executable = fixture(root.path(), "exec sleep 60");
    let (tx, mut events) = broadcast::channel(8);
    let mut req = request(executable, root.path());
    req.lifecycle = Some(tx);
    let task = tokio::spawn(runtime::launch(req));
    let profile = match events.recv().await.unwrap() {
        ProcessEvent::Spawned { profile, .. } => profile,
        _ => panic!("first event must be spawned"),
    };
    assert!(ProfileLease::acquire(&profile).is_err());
    task.abort();
    assert!(task.await.err().unwrap().is_cancelled());
    assert!(matches!(
        stopped(&mut events).await,
        ProcessEvent::Stopped {
            forced: true,
            temporary_profile_removed: true,
            ..
        }
    ));
    assert!(!profile.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn readiness_error_waits_for_reaping_and_profile_removal_before_returning() {
    let root = root();
    let executable = fixture(
        root.path(),
        "printf '%s\\n' 'DevTools listening on ws://private.invalid:9222/browser' >&2\nexec sleep 60",
    );
    let (tx, mut events) = broadcast::channel(8);
    let mut req = request(executable, root.path());
    req.lifecycle = Some(tx);
    let error = runtime::launch(req).await.err().expect("invalid endpoint");
    assert!(matches!(error, RuntimeError::Startup(_)));
    assert!(!error.cleanup_unverified());
    let profile = stopped_before_return(&mut events);
    assert!(!profile.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn context_validation_error_waits_for_reaping_and_releases_persistent_lock() {
    let root = root();
    let executable = fixture(
        root.path(),
        "printf '%s\\n' 'DevTools listening on ws://127.0.0.1:0/browser' >&2\nexec sleep 60",
    );
    let profile = root.path().join("persistent");
    std::fs::create_dir(&profile).unwrap();
    std::fs::write(profile.join("owner-note"), "preserve").unwrap();
    let (tx, mut events) = broadcast::channel(8);
    let mut req = request(executable, root.path());
    req.profile = Some(profile.clone());
    req.options.context.storage_state = Some(json!({"cookies":"invalid"}));
    req.shutdown_timeout = Duration::from_millis(25);
    req.lifecycle = Some(tx);
    let error = runtime::launch(req)
        .await
        .err()
        .expect("invalid storage state");
    assert!(matches!(error, RuntimeError::Invalid(_)), "{error}");
    assert!(!error.cleanup_unverified());
    assert_eq!(stopped_before_return(&mut events), profile);
    let lease = ProfileLease::acquire(&profile).expect("lease released before error return");
    drop(lease);
    assert_eq!(
        std::fs::read_to_string(profile.join("owner-note")).unwrap(),
        "preserve"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cdp_connection_error_waits_for_reaping_before_returning() {
    let root = root();
    let executable = fixture(
        root.path(),
        "printf '%s\\n' 'DevTools listening on ws://127.0.0.1:0/browser' >&2\nexec sleep 60",
    );
    let (tx, mut events) = broadcast::channel(8);
    let mut req = request(executable, root.path());
    req.shutdown_timeout = Duration::from_millis(25);
    req.lifecycle = Some(tx);
    let error = runtime::launch(req).await.err().expect("no CDP listener");
    assert!(matches!(error, RuntimeError::Automation(_)), "{error}");
    assert!(!error.cleanup_unverified());
    let profile = stopped_before_return(&mut events);
    assert!(!profile.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn startup_deadline_waits_for_reaping_before_returning() {
    let root = root();
    let executable = fixture(root.path(), "exec sleep 60");
    let (tx, mut events) = broadcast::channel(8);
    let mut req = request(executable, root.path());
    req.startup_timeout = Duration::from_millis(25);
    req.lifecycle = Some(tx);
    let error = runtime::launch(req)
        .await
        .err()
        .expect("readiness deadline");
    assert!(matches!(error, RuntimeError::StartupTimeout), "{error}");
    let profile = stopped_before_return(&mut events);
    assert!(!profile.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn cooperative_cancellation_is_awaitable_until_child_and_profile_are_gone() {
    let root = root();
    let executable = fixture(root.path(), "exec sleep 60");
    let (tx, mut events) = broadcast::channel(8);
    let (cancel, cancelled) = watch::channel(false);
    let mut req = request(executable, root.path());
    req.lifecycle = Some(tx);
    req.cancellation = Some(cancelled);
    let task = tokio::spawn(runtime::launch(req));
    let profile = match events.recv().await.unwrap() {
        ProcessEvent::Spawned { profile, .. } => profile,
        _ => panic!("expected spawn event"),
    };
    assert!(ProfileLease::acquire(&profile).is_err());
    cancel.send_replace(true);
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cooperative stop deadline")
        .unwrap()
        .err()
        .expect("cancelled startup");
    assert!(matches!(error, RuntimeError::Cancelled), "{error}");
    assert!(!error.cleanup_unverified());
    assert!(matches!(
        events.try_recv(),
        Ok(ProcessEvent::Stopped { .. })
    ));
    assert!(!profile.exists());
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn unverified_shutdown_quarantines_profile_instead_of_releasing_its_lock() {
    let root = root();
    let executable = fixture(root.path(), "exec sleep 60");
    let (tx, mut events) = broadcast::channel(8);
    let (cancel, cancelled) = watch::channel(false);
    let mut req = request(executable, root.path());
    req.lifecycle = Some(tx);
    req.cancellation = Some(cancelled);
    let task = tokio::spawn(runtime::launch(req));
    let (profile, pid) = match events.recv().await.unwrap() {
        ProcessEvent::Spawned {
            profile,
            process_id,
        } => (profile, process_id),
        _ => panic!("spawn must be first"),
    };
    let pid = rustix::process::Pid::from_raw(pid.try_into().unwrap()).unwrap();
    // Reap only this test-owned process synchronously. With a current-thread
    // runtime and no await here, the actor cannot race us for the child status.
    // This deterministically removes its reservation; no timeout guess or
    // process-global reaper/signal mutation is involved.
    rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
    rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::empty()).unwrap();
    cancel.send_replace(true);
    let error = task
        .await
        .unwrap()
        .err()
        .expect("stolen process identity must make cleanup explicitly unverified");
    assert!(
        matches!(error, RuntimeError::LaunchCleanup { .. }),
        "{error}"
    );
    assert!(error.cleanup_unverified(), "{error}");
    assert!(matches!(
        events.try_recv(),
        Ok(ProcessEvent::CleanupUnverified { .. })
    ));
    assert!(profile.exists());
    assert!(
        ProfileLease::acquire(&profile).is_err(),
        "unverified ownership must keep the profile locked"
    );
}

#[tokio::test]
async fn pre_cancelled_launch_performs_no_filesystem_or_process_work() {
    let root = root();
    let (tx, mut events) = broadcast::channel(8);
    let (cancel, cancelled) = watch::channel(true);
    let mut req = request(root.path().join("missing-executable"), root.path());
    req.lifecycle = Some(tx);
    req.cancellation = Some(cancelled);
    let error = runtime::launch(req)
        .await
        .err()
        .expect("pre-cancelled startup");
    assert!(matches!(error, RuntimeError::Cancelled));
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    assert!(matches!(
        events.try_recv(),
        Err(broadcast::error::TryRecvError::Closed)
    ));
    drop(cancel);
}

#[cfg(unix)]
#[tokio::test]
async fn stock_backend_refuses_binary_only_fingerprint_features_before_process_launch() {
    let root = root();
    let executable = fixture(root.path(), "exit 99");
    let mut req = request(executable, root.path());
    req.options.stealth_args = true;
    let (tx, mut events) = broadcast::channel(8);
    req.lifecycle = Some(tx);
    assert!(matches!(
        runtime::launch(req).await,
        Err(RuntimeError::UnsupportedCapabilities(_))
    ));
    assert!(matches!(
        events.try_recv(),
        Err(broadcast::error::TryRecvError::Closed)
    ));
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

async fn http_fixture() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request).await;
                let body = "<!doctype html><html><body><h1>Profile test</h1></body></html>";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (format!("http://{address}/"), task)
}

#[tokio::test]
#[ignore = "requires NOXVIOLA_TEST_BROWSER; real persistent cookies/localStorage and profile lock"]
async fn explicit_close_releases_profile_and_restart_restores_actual_storage() {
    let root = root();
    let profile = root.path().join("persistent-profile");
    std::fs::create_dir(&profile).unwrap();
    std::fs::write(profile.join("owner-note"), "preserve").unwrap();
    let (url, server) = http_fixture().await;
    let mut req = real_request(root.path());
    req.profile = Some(profile.clone());
    req.options.context.accept_downloads = Some(true);
    req.options.context.device_scale_factor = Some(2.0);
    let browser = runtime::launch(req.clone()).await.unwrap();
    assert!(ProfileLease::acquire(&profile).is_err());
    assert!(matches!(
        runtime::launch(req.clone()).await,
        Err(RuntimeError::Profile(_))
    ));
    assert_eq!(
        browser.receipt().download_directory,
        Some(profile.join("Downloads"))
    );
    let page = browser.context().new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    assert_eq!(page.evaluate("devicePixelRatio").await.unwrap(), json!(2));
    page.evaluate("localStorage.setItem('noxviola-test','persistent');document.cookie='noxviola_test=durable;Max-Age=3600;Path=/';true").await.unwrap();
    let report = browser.close_with_report().await.unwrap();
    assert!(report.exited_successfully && !report.forced && !report.temporary_profile_removed);
    let lease = ProfileLease::acquire(&profile).unwrap();
    drop(lease);
    let browser = runtime::launch(req).await.unwrap();
    let page = browser.context().new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    assert_eq!(
        page.evaluate("localStorage.getItem('noxviola-test')")
            .await
            .unwrap(),
        json!("persistent")
    );
    assert_eq!(
        page.evaluate("document.cookie.includes('noxviola_test=durable')")
            .await
            .unwrap(),
        json!(true)
    );
    browser.close().await.unwrap();
    server.abort();
    assert_eq!(
        std::fs::read_to_string(profile.join("owner-note")).unwrap(),
        "preserve"
    );
}

#[tokio::test]
#[ignore = "requires NOXVIOLA_TEST_BROWSER; real drop ownership and ephemeral cleanup"]
async fn managed_drop_gracefully_reaps_and_removes_only_ephemeral_profile() {
    let root = root();
    std::fs::write(root.path().join("owner-data"), "unique").unwrap();
    let (tx, mut events) = broadcast::channel(8);
    let mut req = real_request(root.path());
    req.lifecycle = Some(tx);
    let browser = runtime::launch(req).await.unwrap();
    let profile = browser.receipt().profile.clone();
    assert!(profile.exists());
    drop(browser);
    assert!(matches!(
        stopped(&mut events).await,
        ProcessEvent::Stopped {
            forced: false,
            temporary_profile_removed: true,
            ..
        }
    ));
    assert!(!profile.exists());
    assert_eq!(
        std::fs::read_to_string(root.path().join("owner-data")).unwrap(),
        "unique"
    );
}
