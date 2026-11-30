//! Process ownership for an explicitly selected CDP-compatible engine.
//!
//! This is Rust control-plane code, not a Rust replacement for an external
//! rendering engine. Stock Chromium rejects requested fingerprint capabilities.
use crate::{
    automation::{self, Browser, Context},
    config::{LaunchOptions, PreparedLaunch},
    engine::{self, LicenseDenial, LicenseGuard},
    profile::ProfileLease,
    proxy::ProxyBridge,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};
use thiserror::Error;
use tokio::{
    io::{AsyncReadExt, BufReader},
    process::Command,
    sync::{broadcast, oneshot, watch},
    task::JoinHandle,
};

mod process_tree;
use process_tree::OwnedChild;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EngineKind {
    /// Standards/protocol test backend. Cannot supply Cloak engine patches.
    Chromium,
    /// A separately installed licensed Cloak binary, never downloaded implicitly.
    CloakChromium,
}

#[derive(Clone, Debug)]
pub struct LaunchRequest {
    pub executable: PathBuf,
    pub engine: EngineKind,
    pub options: LaunchOptions,
    pub profile: Option<PathBuf>,
    /// All disposable profiles are created here and removed only after exit.
    pub runtime_root: PathBuf,
    pub startup_timeout: Duration,
    pub shutdown_timeout: Duration,
    pub geoip_database: Option<PathBuf>,
    /// Event-driven supervision. Broadcast lag is explicit to subscribers.
    pub lifecycle: Option<broadcast::Sender<ProcessEvent>>,
    /// Cooperative startup cancellation. Await `launch` after signalling true;
    /// its error is returned only after shutdown has been observed or explicitly
    /// reported unverified. Dropping the sender also requests cancellation.
    pub cancellation: Option<watch::Receiver<bool>>,
}

impl LaunchRequest {
    pub fn new(executable: impl Into<PathBuf>, runtime_root: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            engine: EngineKind::Chromium,
            options: LaunchOptions {
                stealth_args: false,
                ..Default::default()
            },
            profile: None,
            runtime_root: runtime_root.into(),
            startup_timeout: Duration::from_secs(30),
            shutdown_timeout: Duration::from_secs(5),
            geoip_database: None,
            lifecycle: None,
            cancellation: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ProcessEvent {
    Spawned {
        process_id: u32,
        profile: PathBuf,
    },
    Stopped {
        process_id: u32,
        forced: bool,
        temporary_profile_removed: bool,
        termination_scope: TerminationScope,
        termination_verified: bool,
    },
    CleanupUnverified {
        process_id: u32,
        termination_scope: TerminationScope,
    },
}

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    #[error(transparent)]
    Profile(#[from] crate::profile::ProfileError),
    #[error(transparent)]
    Automation(#[from] automation::AutomationError),
    #[error(transparent)]
    GeoIp(#[from] crate::geoip::GeoIpError),
    #[error(transparent)]
    Engine(#[from] engine::EngineError),
    #[error(transparent)]
    License(#[from] LicenseDenial),
    #[error("selected backend does not implement required engine capabilities: {0}")]
    UnsupportedCapabilities(String),
    #[error("invalid launch request: {0}")]
    Invalid(&'static str),
    #[error("browser failed before it published a loopback CDP endpoint ({0})")]
    Startup(String),
    #[error("browser startup timed out")]
    StartupTimeout,
    #[error("browser launch cancelled")]
    Cancelled,
    #[error("browser worker terminated unexpectedly")]
    Worker,
    #[error("browser did not shut down cleanly: {0}")]
    Shutdown(String),
    #[error("browser process {process_id} cleanup is unverified: {reason}")]
    ShutdownUnverified {
        process_id: u32,
        reason: &'static str,
    },
    #[error("{launch_error}; cleanup also failed: {cleanup_error}")]
    LaunchCleanup {
        launch_error: Box<RuntimeError>,
        cleanup_error: Box<RuntimeError>,
    },
    #[error(
        "Windows process creation did not provide a containment receipt; profile retained: {0}"
    )]
    SpawnCleanupUnverified(std::io::Error),
    #[error("proxy gateway could not start: {0}")]
    Proxy(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl RuntimeError {
    /// Supervisors must retain the process reservation when cleanup cannot be
    /// confirmed. In particular, timing out a join never aborts the child actor.
    pub fn cleanup_unverified(&self) -> bool {
        matches!(
            self,
            Self::ShutdownUnverified { .. }
                | Self::LaunchCleanup { .. }
                | Self::SpawnCleanupUnverified(_)
        )
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct LaunchReceipt {
    pub engine: EngineKind,
    pub executable: PathBuf,
    pub profile: PathBuf,
    pub persistent: bool,
    pub process_id: u32,
    pub endpoint: String,
    pub fingerprint_seed: Option<u32>,
    pub engine_requirements: Vec<String>,
    pub source_patch_parity_verified: bool,
    pub pure_rust_rendering_engine: bool,
    pub download_directory: Option<PathBuf>,
    pub engine_compatibility: engine::EngineReceipt,
    pub proxy_transport: ProxyTransport,
}

/// The Cloak transport preserves native UDP and proxy features. Stock Chromium
/// uses the Rust TCP gateway because it lacks Cloak's native authentication path.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProxyTransport {
    None,
    NativeEngine,
    RustBridge,
}

/// Process shutdown evidence, not a claim that every website has flushed data.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TerminationScope {
    /// A Unix process group. Deliberately escaped descendants are outside it.
    UnixProcessGroup,
    /// A Windows Job Object assigned before the process is allowed to execute.
    WindowsJob,
    /// Only the launched leader has been observed. Descendants are unverified.
    LeaderOnly,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShutdownReceipt {
    pub exit_code: Option<i32>,
    pub exited_successfully: bool,
    pub forced: bool,
    pub temporary_profile_removed: bool,
    pub termination_scope: TerminationScope,
    /// Confirms all processes within `termination_scope` have stopped.
    pub termination_verified: bool,
}

/// Explicit destruction order matters on Windows: close the profile lock file
/// before removing its directory. All these resources outlive process reaping.
struct ProcessResources {
    lease: Option<ProfileLease>,
    temporary: Option<tempfile::TempDir>,
    proxy: Option<ProxyBridge>,
    license_guard: Option<LicenseGuard>,
}

// A failed verification cannot make a possibly live profile reusable. The
// supervisor also retains its process reservation, bounding these quarantines.
// They hold only task-owned process/profile resources; no recovery polling runs.
struct QuarantinedProcess {
    _child: Option<OwnedChild>,
    _resources: ProcessResources,
}

fn quarantine(child: Option<OwnedChild>, mut resources: ProcessResources) {
    static OWNERSHIP: std::sync::OnceLock<std::sync::Mutex<Vec<QuarantinedProcess>>> =
        std::sync::OnceLock::new();
    resources.proxy.take();
    OWNERSHIP
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(QuarantinedProcess {
            _child: child,
            _resources: resources,
        });
}

struct ActiveProcess {
    child: Option<OwnedChild>,
    resources: Option<ProcessResources>,
}

impl Drop for ActiveProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.force_stop();
            if let Some(resources) = self.resources.take() {
                // Covers task/runtime abortion and panic as well as explicit
                // verification errors. A profile lease never drops merely
                // because its async process actor stopped being polled.
                quarantine(Some(child), resources);
            }
        }
    }
}

impl ProcessResources {
    fn lease(&self) -> &ProfileLease {
        self.lease.as_ref().expect("active profile lease")
    }
    fn release(mut self) -> Result<bool, RuntimeError> {
        self.proxy.take();
        self.license_guard.take();
        self.lease.take();
        if let Some(temporary) = self.temporary.take() {
            temporary.close()?;
            return Ok(true);
        }
        Ok(false)
    }
}
impl Drop for ProcessResources {
    fn drop(&mut self) {
        self.proxy.take();
        self.license_guard.take();
        self.lease.take();
        self.temporary.take();
    }
}

pub struct ManagedBrowser {
    browser: Browser,
    context: Context,
    receipt: LaunchReceipt,
    shutdown: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<Result<ShutdownReceipt, RuntimeError>>>,
    shutdown_budget: Duration,
    license_guard: Option<LicenseGuard>,
}

impl ManagedBrowser {
    pub fn browser(&self) -> &Browser {
        &self.browser
    }
    pub fn context(&self) -> &Context {
        &self.context
    }
    pub fn receipt(&self) -> &LaunchReceipt {
        &self.receipt
    }
    pub fn license_denial(&self) -> Option<LicenseDenial> {
        self.license_guard.as_ref().and_then(LicenseGuard::denial)
    }
    pub async fn close(self) -> Result<(), RuntimeError> {
        let guard = self.license_guard.clone();
        let receipt = self.close_with_report().await?;
        if let Some(guard) = guard
            && let Some(denial) = guard
                .denial()
                .or_else(|| receipt.exit_code.and_then(LicenseDenial::from_exit_code))
        {
            return Err(denial.into());
        }
        if receipt.forced {
            return Err(RuntimeError::Shutdown(
                "process required force termination; profile flush is unverified".into(),
            ));
        }
        if !receipt.exited_successfully {
            return Err(RuntimeError::Shutdown(format!(
                "process exit code {:?}",
                receipt.exit_code
            )));
        }
        Ok(())
    }
    pub async fn close_with_report(mut self) -> Result<ShutdownReceipt, RuntimeError> {
        // The actor closes the browser and owns its profile until wait completes.
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let receipt = if let Some(worker) = self.worker.take() {
            await_shutdown(worker, self.shutdown_budget, self.receipt.process_id).await?
        } else {
            return Err(RuntimeError::Worker);
        };
        self.browser.disconnect();
        Ok(receipt)
    }
}
impl Drop for ManagedBrowser {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        self.browser.disconnect();
    }
}

/// Bound caller waits without transferring child ownership back to a caller.
/// On timeout the JoinHandle detaches; the actor continues retaining its child,
/// proxy and profile lease until the operating system confirms process exit.
async fn await_shutdown(
    mut worker: JoinHandle<Result<ShutdownReceipt, RuntimeError>>,
    budget: Duration,
    process_id: u32,
) -> Result<ShutdownReceipt, RuntimeError> {
    match tokio::time::timeout(budget, &mut worker).await {
        Ok(Ok(Ok(receipt))) => Ok(receipt),
        Ok(Ok(Err(error))) if error.cleanup_unverified() => Err(error),
        Ok(Ok(Err(_))) => Err(RuntimeError::ShutdownUnverified {
            process_id,
            reason: "process reaping or profile cleanup failed",
        }),
        Ok(Err(_)) => Err(RuntimeError::ShutdownUnverified {
            process_id,
            reason: "process actor terminated without a cleanup receipt",
        }),
        Err(_) => Err(RuntimeError::ShutdownUnverified {
            process_id,
            reason: "shutdown deadline elapsed; process actor retains ownership",
        }),
    }
}

async fn cancellation_requested(cancellation: &mut Option<watch::Receiver<bool>>) {
    let Some(receiver) = cancellation else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if *receiver.borrow_and_update() {
            return;
        }
        if receiver.changed().await.is_err() {
            return;
        }
    }
}

fn cancelled_now(cancellation: &Option<watch::Receiver<bool>>) -> bool {
    cancellation
        .as_ref()
        .is_some_and(|receiver| *receiver.borrow() || receiver.has_changed().is_err())
}

pub async fn launch(mut request: LaunchRequest) -> Result<ManagedBrowser, RuntimeError> {
    let mut cancellation = request.cancellation.take();
    if cancelled_now(&cancellation) {
        return Err(RuntimeError::Cancelled);
    }
    if request.startup_timeout.is_zero() || request.shutdown_timeout.is_zero() {
        return Err(RuntimeError::Invalid("timeouts must be positive"));
    }
    let shutdown_budget = request
        .shutdown_timeout
        .checked_mul(3)
        .and_then(|budget| budget.checked_add(Duration::from_millis(250)))
        .filter(|budget| tokio::time::Instant::now().checked_add(*budget).is_some())
        .ok_or(RuntimeError::Invalid(
            "shutdown timeout overflows a deadline",
        ))?;
    if tokio::time::Instant::now()
        .checked_add(request.startup_timeout)
        .is_none()
    {
        return Err(RuntimeError::Invalid(
            "startup timeout overflows a deadline",
        ));
    }
    let executable = tokio::fs::canonicalize(&request.executable).await?;
    if !tokio::fs::metadata(&executable).await?.is_file() {
        return Err(RuntimeError::Invalid("executable is not a file"));
    }
    crate::artifact::reject_symlink_ancestors(&request.runtime_root)
        .map_err(|_| RuntimeError::Invalid("runtime root contains a link"))?;
    tokio::fs::create_dir_all(&request.runtime_root).await?;
    let root = request.runtime_root.clone();
    let persistent = request.profile.is_some();
    let profile_path = request.profile.clone();
    let needs_seed = request.options.needs_persistent_seed();
    let explicit_seed = request.options.fingerprint_seed;
    let (resources, seed) = tokio::task::spawn_blocking(move || {
        let temporary = if profile_path.is_none() {
            Some(
                tempfile::Builder::new()
                    .prefix("session-")
                    .tempdir_in(root)?,
            )
        } else {
            None
        };
        let path = profile_path
            .as_deref()
            .unwrap_or_else(|| temporary.as_ref().expect("temporary created").path());
        let lease = ProfileLease::acquire(path)?;
        let seed = lease.seed(explicit_seed, needs_seed)?;
        Ok::<_, RuntimeError>((
            ProcessResources {
                lease: Some(lease),
                temporary,
                proxy: None,
                license_guard: None,
            },
            seed,
        ))
    })
    .await
    .map_err(|_| RuntimeError::Worker)??;

    if cancelled_now(&cancellation) {
        return Err(RuntimeError::Cancelled);
    }

    let (needs_exit_ip, needs_database) = geoip_requirements(&request.options);
    let geo = if needs_exit_ip {
        let ip = tokio::select! {
            biased;
            _ = cancellation_requested(&mut cancellation) => return Err(RuntimeError::Cancelled),
            result = crate::geoip::resolve_proxy_exit_ip(request.options.proxy.as_ref()) => result?,
        };
        if needs_database {
            let path = request.geoip_database.clone().ok_or(RuntimeError::Invalid(
                "GeoIP requires a local MaxMind city database",
            ))?;
            Some(
                tokio::task::spawn_blocking(move || crate::geoip::lookup_database(&path, ip))
                    .await
                    .map_err(|_| RuntimeError::Worker)??,
            )
        } else {
            Some(crate::config::GeoLocation {
                exit_ip: Some(ip),
                ..Default::default()
            })
        }
    } else {
        None
    };
    let prepared = request.options.prepare(seed, geo.as_ref())?;
    validate_backend(request.engine, &prepared)?;
    let profile = resources.lease().path().to_owned();
    let engine_options = request.options.engine_options.clone();
    let engine_executable = executable.clone();
    let engine_profile = profile.clone();
    let engine_root = request.runtime_root.clone();
    let cloak = request.engine == EngineKind::CloakChromium;
    // The blocking setup may write a Widevine hint. Move the lease into that
    // task so a cancelled launch cannot release the profile while it writes.
    let (mut resources, engine) = tokio::task::spawn_blocking(move || {
        let engine = engine::prepare(
            &engine_options,
            &engine_executable,
            &engine_profile,
            &engine_root,
            cloak,
        )?;
        Ok::<_, engine::EngineError>((resources, engine))
    })
    .await
    .map_err(|_| RuntimeError::Worker)??;
    let license_guard = engine.guard.clone();
    resources.license_guard = license_guard.clone();
    let native_proxy = prepared
        .proxy
        .as_ref()
        .filter(|_| cloak)
        .map(engine::native_proxy_argument)
        .transpose()?;
    resources.proxy = if let Some(proxy) = prepared.proxy.as_ref().filter(|_| !cloak) {
        Some(tokio::select! {
            biased;
            _ = cancellation_requested(&mut cancellation) => return Err(RuntimeError::Cancelled),
            result = ProxyBridge::start(proxy.clone()) => result.map_err(|e| RuntimeError::Proxy(e.to_string()))?,
        })
    } else {
        None
    };
    let mut command = Command::new(&executable);
    engine.apply(&mut command);
    command.args(engine_args(request.engine, &prepared));
    command.arg(format!("--user-data-dir={}", profile.display()));
    command.args([
        "--remote-debugging-address=127.0.0.1",
        "--remote-debugging-port=0",
        "--no-first-run",
        "--no-default-browser-check",
    ]);
    if prepared.headless {
        command.arg("--headless=new");
    }
    if let Some(proxy) = &resources.proxy {
        command.arg(format!("--proxy-server={}", proxy.endpoint()));
    }
    if let Some(argument) = native_proxy {
        command.arg(argument);
    }
    if let Some(proxy) = &prepared.proxy
        && !proxy.bypass.is_empty()
    {
        command.arg(format!("--proxy-bypass-list={}", proxy.bypass));
    }
    command.arg("about:blank");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if cancelled_now(&cancellation) {
        return Err(RuntimeError::Cancelled);
    }
    let startup_deadline = tokio::time::Instant::now() + request.startup_timeout;
    let child = match OwnedChild::spawn(command) {
        Ok(child) => child,
        Err(error) => {
            #[cfg(windows)]
            {
                // Atomic job setup can fail after a suspended child exists.
                // The dependency kills that child/job, but supplies no wait
                // receipt on this error path, so retain profile ownership.
                quarantine(None, resources);
                return Err(RuntimeError::SpawnCleanupUnverified(error));
            }
            #[cfg(not(windows))]
            {
                return Err(error.into());
            }
        }
    };
    let pid = child.id();
    if let Some(events) = &request.lifecycle {
        let _ = events.send(ProcessEvent::Spawned {
            process_id: pid,
            profile: profile.clone(),
        });
    }
    let (ready_tx, ready_rx) = oneshot::channel();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let worker = tokio::spawn(child_actor(
        child,
        resources,
        request.startup_timeout,
        request.shutdown_timeout,
        ready_tx,
        shutdown_rx,
        request.lifecycle,
    ));
    // Every ordinary post-spawn error passes through one shutdown/join path.
    // If this entire future is externally dropped, dropping shutdown_tx still
    // signals the actor, which independently retains all process resources.
    let mut connected = None;
    let initialization = async {
        let endpoint = ready_rx.await.map_err(|_| RuntimeError::Worker)??;
        let mut context_options = context_options(&prepared).await?;
        if cloak {
            // Cloak applies these in its native fingerprint path; CDP overrides
            // would replace that engine behavior.
            context_options.locale = None;
            context_options.timezone = None;
        }
        let browser = Browser::connect(&endpoint).await?;
        if let Some(guard) = &license_guard {
            browser.client().set_license_guard(guard.clone());
        }
        connected = Some(browser.clone());
        let context = browser.default_context(context_options).await?;
        let download_directory = match prepared.context.accept_downloads {
            Some(true) => {
                let directory = profile.join("Downloads");
                crate::artifact::reject_symlink_ancestors(&directory)
                    .map_err(|_| RuntimeError::Invalid("download directory contains a link"))?;
                tokio::fs::create_dir_all(&directory).await?;
                context.set_download_directory(&directory).await?;
                Some(directory)
            }
            Some(false) => {
                browser
                    .client()
                    .execute(
                        "Browser.setDownloadBehavior",
                        serde_json::json!({"behavior":"deny"}),
                        None,
                    )
                    .await
                    .map_err(automation::AutomationError::from)?;
                None
            }
            None => None,
        };
        Ok::<_, RuntimeError>((browser, context, endpoint, download_directory))
    };
    let initialized = tokio::select! {
        biased;
        _ = cancellation_requested(&mut cancellation) => Err(RuntimeError::Cancelled),
        result = tokio::time::timeout_at(startup_deadline, initialization) => result.unwrap_or(Err(RuntimeError::StartupTimeout)),
    };
    let (browser, context, endpoint, download_directory) = match initialized {
        Ok(initialized) => initialized,
        Err(launch_error) => {
            if let Some(browser) = connected {
                browser.disconnect();
            }
            let _ = shutdown_tx.send(());
            return Err(match await_shutdown(worker, shutdown_budget, pid).await {
                Ok(receipt) => license_guard
                    .as_ref()
                    .and_then(LicenseGuard::denial)
                    .or_else(|| {
                        cloak
                            .then_some(receipt.exit_code)
                            .flatten()
                            .and_then(LicenseDenial::from_exit_code)
                    })
                    .map_or(launch_error, RuntimeError::License),
                Err(cleanup_error) => RuntimeError::LaunchCleanup {
                    launch_error: Box::new(launch_error),
                    cleanup_error: Box::new(cleanup_error),
                },
            });
        }
    };
    let receipt = LaunchReceipt {
        engine: request.engine,
        executable,
        profile,
        persistent,
        process_id: pid,
        endpoint,
        fingerprint_seed: prepared.fingerprint_seed.map(|seed| seed.value()),
        engine_requirements: prepared.engine_requirements.clone(),
        source_patch_parity_verified: false,
        pure_rust_rendering_engine: false,
        download_directory,
        engine_compatibility: engine.receipt,
        proxy_transport: match (prepared.proxy.is_some(), cloak) {
            (false, _) => ProxyTransport::None,
            (true, true) => ProxyTransport::NativeEngine,
            (true, false) => ProxyTransport::RustBridge,
        },
    };
    Ok(ManagedBrowser {
        browser,
        context,
        receipt,
        shutdown: Some(shutdown_tx),
        worker: Some(worker),
        shutdown_budget,
        license_guard,
    })
}

/// Run an explicit foreground compatibility command in an owned process scope.
/// Stdio is supplied by the caller. Ctrl-C and dropped callers request cleanup;
/// the supervisor remains alive until bounded group/job verification completes.
pub async fn run_compat_command(command: Command) -> Result<ExitStatus, RuntimeError> {
    let child = OwnedChild::spawn(command)?;
    let process_id = child.id();
    let (cancel, mut cancelled) = oneshot::channel();
    let mut worker = tokio::spawn(async move {
        let mut active = ActiveProcess {
            child: Some(child),
            resources: Some(ProcessResources {
                lease: None,
                temporary: None,
                proxy: None,
                license_guard: None,
            }),
        };
        let child = active.child.as_mut().expect("compatibility process owned");
        let interrupted = tokio::select! {
            _ = &mut cancelled => true,
            _ = child.observe_exit() => false,
        };
        if interrupted {
            let _ = child.interrupt();
        }
        let timeout = Duration::from_secs(5);
        let graceful_deadline = tokio::time::Instant::now() + timeout;
        let observed = matches!(
            tokio::time::timeout_at(
                graceful_deadline,
                child.observe_group_exit(graceful_deadline)
            )
            .await,
            Ok(Ok(()))
        );
        let cleanup_deadline = tokio::time::Instant::now() + timeout;
        match tokio::time::timeout_at(
            cleanup_deadline,
            child.stop_and_verify(observed, cleanup_deadline),
        )
        .await
        {
            Ok(Ok((status, _))) => {
                active.child.take();
                active.resources.take();
                Ok(status)
            }
            _ => Err(RuntimeError::ShutdownUnverified {
                process_id,
                reason: "compatibility command process scope could not be verified",
            }),
        }
    });
    let interrupted = tokio::select! {
        result = &mut worker => return result.map_err(|_| RuntimeError::Worker)?,
        signal = tokio::signal::ctrl_c() => signal,
    };
    let _ = cancel.send(());
    let result = worker.await.map_err(|_| RuntimeError::Worker)??;
    interrupted?;
    Ok(result)
}

fn validate_backend(kind: EngineKind, prepared: &PreparedLaunch) -> Result<(), RuntimeError> {
    let unsupported: Vec<_> = prepared
        .engine_requirements
        .iter()
        .filter(|feature| {
            kind == EngineKind::Chromium
                && feature.starts_with("fingerprint")
                && !matches!(
                    feature.as_str(),
                    "fingerprint-timezone" | "fingerprint-locale"
                )
        })
        .cloned()
        .collect();
    if !unsupported.is_empty() {
        return Err(RuntimeError::UnsupportedCapabilities(
            unsupported.join(", "),
        ));
    }
    if !prepared.context.extra.is_empty() {
        return Err(RuntimeError::UnsupportedCapabilities(
            prepared
                .context
                .extra
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    Ok(())
}

fn engine_args(kind: EngineKind, prepared: &PreparedLaunch) -> Vec<String> {
    prepared
        .args
        .iter()
        .filter(|arg| kind != EngineKind::Chromium || !arg.starts_with("--fingerprint"))
        .cloned()
        .collect()
}

fn geoip_requirements(options: &LaunchOptions) -> (bool, bool) {
    let raw = |keys: &[&str]| {
        options.args.iter().rev().find_map(|arg| {
            arg.split_once('=')
                .filter(|(key, _)| keys.contains(key))
                .map(|(_, value)| value)
        })
    };
    let explicit_timezone = options.timezone.is_some()
        || options.timezone_id.is_some()
        || raw(&["--fingerprint-timezone"]).is_some();
    let explicit_locale =
        options.locale.is_some() || raw(&["--lang", "--fingerprint-locale"]).is_some();
    let needs_database = options.geoip && !(explicit_timezone && explicit_locale);
    let needs_exit = needs_database
        || (options.proxy.is_some()
            && (options.geoip
                || raw(&["--fingerprint-webrtc-ip"]).or(options.fingerprint.webrtc_ip.as_deref())
                    == Some("auto")));
    (needs_exit, needs_database)
}

async fn context_options(
    prepared: &PreparedLaunch,
) -> Result<automation::ContextOptions, RuntimeError> {
    let config = &prepared.context;
    let state = match &config.storage_state {
        Some(serde_json::Value::String(path)) => Some(automation::StorageState::read(path).await?),
        Some(value) => Some(
            serde_json::from_value(value.clone())
                .map_err(|_| RuntimeError::Invalid("storage_state is not a valid state object"))?,
        ),
        None => None,
    };
    Ok(automation::ContextOptions {
        viewport: config.viewport.as_ref().map(|v| automation::Viewport {
            width: v.width,
            height: v.height,
            device_scale_factor: config.device_scale_factor.unwrap_or(1.0),
            mobile: config.is_mobile,
        }),
        device_scale_factor: config.device_scale_factor,
        is_mobile: config.is_mobile,
        user_agent: config.user_agent.clone(),
        locale: prepared.locale.clone(),
        timezone: prepared.timezone.clone(),
        color_scheme: config.color_scheme.clone(),
        screen: config.screen.clone(),
        contrast: config.contrast.clone(),
        bypass_csp: config.bypass_csp,
        block_service_workers: config.service_workers.as_deref() == Some("block"),
        http_credentials: config.http_credentials.clone(),
        geolocation: config
            .geolocation
            .as_ref()
            .map(|geo| automation::Geolocation {
                latitude: geo.latitude,
                longitude: geo.longitude,
                accuracy: geo.accuracy,
            }),
        permissions: config.permissions.clone(),
        extra_http_headers: config.extra_http_headers.clone(),
        storage_state: state,
        offline: config.offline,
        java_script_enabled: config.java_script_enabled,
        ignore_https_errors: config.ignore_https_errors,
        has_touch: config.has_touch.then_some(true),
        reduced_motion: config.reduced_motion.clone(),
        forced_colors: config.forced_colors.clone(),
        base_url: config.base_url.clone(),
        ..Default::default()
    })
}

async fn child_actor(
    child: OwnedChild,
    resources: ProcessResources,
    startup_timeout: Duration,
    shutdown_timeout: Duration,
    ready: oneshot::Sender<Result<String, RuntimeError>>,
    mut shutdown: oneshot::Receiver<()>,
    lifecycle: Option<broadcast::Sender<ProcessEvent>>,
) -> Result<ShutdownReceipt, RuntimeError> {
    let mut active = ActiveProcess {
        child: Some(child),
        resources: Some(resources),
    };
    let child = active.child.as_mut().expect("active process owner");
    let pid = child.id();
    let stderr = child.take_stderr().expect("stderr piped");
    let mut stderr = BufReader::new(stderr);
    let mut diagnostic = StartupDiagnostic::default();
    enum Startup {
        Cancelled,
        Exited(std::io::Result<()>),
        Endpoint(Result<String, RuntimeError>),
    }
    let start = tokio::select! {
        _ = &mut shutdown => Startup::Cancelled,
        status = child.observe_exit() => Startup::Exited(status),
        result = tokio::time::timeout(startup_timeout, read_endpoint(&mut stderr, &mut diagnostic)) => Startup::Endpoint(result.unwrap_or(Err(RuntimeError::StartupTimeout))),
    };
    let mut early_exit = false;
    let endpoint = match start {
        Startup::Cancelled => Err(RuntimeError::Startup("launch cancelled".into())),
        Startup::Exited(status) => {
            let _ = tokio::time::timeout(
                Duration::from_millis(250),
                collect_diagnostics(&mut stderr, &mut diagnostic),
            )
            .await;
            match status {
                Ok(()) => {
                    early_exit = true;
                    Err(RuntimeError::Startup(format!(
                        "process exited; {}",
                        diagnostic.summary()
                    )))
                }
                Err(_) => Err(RuntimeError::Startup(format!(
                    "process wait failed; {}",
                    diagnostic.summary()
                ))),
            }
        }
        Startup::Endpoint(Err(RuntimeError::Startup(message))) => Err(RuntimeError::Startup(
            format!("{message}; {}", diagnostic.summary()),
        )),
        Startup::Endpoint(result) => result,
    };
    let endpoint_for_close = endpoint.as_ref().ok().cloned();
    let success = endpoint.is_ok();
    let receiver_alive = ready.send(endpoint).is_ok();
    if success && receiver_alive {
        let drain = async {
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        };
        tokio::pin!(drain);
        tokio::select! {
            _ = &mut shutdown => {},
            status = child.observe_exit() => early_exit = status.is_ok(),
            _ = &mut drain => { early_exit = tokio::select! { _ = &mut shutdown => false, result = child.observe_exit() => result.is_ok() }; },
        }
    }
    // Graceful close gives cookies and storage a chance to flush even on Drop.
    if let Some(endpoint) = endpoint_for_close {
        if !early_exit {
            let close = async {
                let browser = Browser::connect_with_options(
                    &endpoint,
                    crate::cdp::CdpOptions {
                        connect_timeout: shutdown_timeout,
                        command_timeout: shutdown_timeout,
                        ..Default::default()
                    },
                )
                .await?;
                let result = browser.close().await;
                browser.disconnect();
                result
            };
            let _ = tokio::time::timeout(shutdown_timeout, close).await;
        }
        let graceful_deadline = tokio::time::Instant::now() + shutdown_timeout;
        early_exit = matches!(
            tokio::time::timeout_at(
                graceful_deadline,
                child.observe_group_exit(graceful_deadline)
            )
            .await,
            Ok(Ok(()))
        );
    }
    let scope = child.scope();
    let cleanup_deadline = tokio::time::Instant::now() + shutdown_timeout;
    let cleanup = tokio::time::timeout_at(
        cleanup_deadline,
        child.stop_and_verify(early_exit, cleanup_deadline),
    )
    .await;
    match cleanup {
        Ok(Ok((status, forced))) => {
            active.child.take();
            finish_process(
                active.resources.take().expect("active profile owner"),
                status,
                forced,
                pid,
                scope,
                &lifecycle,
            )
        }
        result => {
            let reason = if result.is_err() {
                "owned process scope shutdown deadline elapsed; profile lease retained"
            } else {
                "owned process scope termination could not be verified; profile lease retained"
            };
            if let Some(events) = &lifecycle {
                let _ = events.send(ProcessEvent::CleanupUnverified {
                    process_id: pid,
                    termination_scope: scope,
                });
            }
            Err(RuntimeError::ShutdownUnverified {
                process_id: pid,
                reason,
            })
        }
    }
}

fn finish_process(
    resources: ProcessResources,
    status: ExitStatus,
    forced: bool,
    pid: u32,
    termination_scope: TerminationScope,
    lifecycle: &Option<broadcast::Sender<ProcessEvent>>,
) -> Result<ShutdownReceipt, RuntimeError> {
    let removed = resources.release()?;
    if let Some(events) = lifecycle {
        let _ = events.send(ProcessEvent::Stopped {
            process_id: pid,
            forced,
            temporary_profile_removed: removed,
            termination_scope,
            termination_verified: true,
        });
    }
    Ok(ShutdownReceipt {
        exit_code: status.code(),
        exited_successfully: status.success(),
        forced,
        temporary_profile_removed: removed,
        termination_scope,
        termination_verified: true,
    })
}

/// Never return arbitrary browser stderr: it can contain URLs and credentials.
/// Only allowlisted diagnostic categories survive to the error message.
#[derive(Default)]
struct StartupDiagnostic {
    categories: BTreeSet<&'static str>,
}
impl StartupDiagnostic {
    fn observe(&mut self, text: &str) {
        if text.contains("socket() failed") && text.contains("Operation not permitted") {
            self.categories
                .insert("OS policy denied socket creation (EPERM)");
        }
        if text.contains("No usable sandbox") || text.contains("Failed to move to new namespace") {
            self.categories.insert("browser sandbox unavailable");
        }
        if text.contains("error while loading shared libraries") {
            self.categories
                .insert("required shared library unavailable");
        }
        if text.contains("Missing X server") || text.contains("Unable to open X display") {
            self.categories.insert("headed display unavailable");
        }
        if text.contains("Address already in use") {
            self.categories.insert("requested address already in use");
        }
        if text.contains("SingletonLock") && text.contains("already") {
            self.categories.insert("browser profile is already in use");
        }
    }
    fn summary(&self) -> String {
        if self.categories.is_empty() {
            "no recognized startup diagnostic; raw logs withheld".into()
        } else {
            self.categories
                .iter()
                .copied()
                .collect::<Vec<_>>()
                .join("; ")
        }
    }
}

async fn collect_diagnostics(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    diagnostic: &mut StartupDiagnostic,
) -> Result<(), std::io::Error> {
    let mut chunk = [0u8; 2048];
    let mut tail = String::new();
    let mut consumed = 0;
    while consumed < 64 * 1024 {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        consumed += n;
        tail.push_str(&String::from_utf8_lossy(&chunk[..n]));
        diagnostic.observe(&tail);
        if tail.len() > 4096 {
            tail = tail
                .chars()
                .rev()
                .take(2048)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
        }
    }
    Ok(())
}

async fn read_endpoint(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    diagnostic: &mut StartupDiagnostic,
) -> Result<String, RuntimeError> {
    let mut chunk = [0u8; 2048];
    let mut tail = String::new();
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            return Err(RuntimeError::Startup("debug stream closed".into()));
        }
        tail.push_str(&String::from_utf8_lossy(&chunk[..n]));
        diagnostic.observe(&tail);
        while let Some(newline) = tail.find('\n') {
            let line = tail[..newline].trim();
            if let Some(endpoint) = line.strip_prefix("DevTools listening on ") {
                let url = url::Url::parse(endpoint)
                    .map_err(|_| RuntimeError::Startup("invalid debug endpoint".into()))?;
                if url.scheme() != "ws"
                    || !url.host_str().is_some_and(|host| {
                        host.parse::<std::net::IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback())
                    })
                    || url.port().is_none()
                    || !url.username().is_empty()
                    || url.password().is_some()
                {
                    return Err(RuntimeError::Startup(
                        "debug endpoint is not loopback".into(),
                    ));
                }
                return Ok(endpoint.to_owned());
            }
            tail.drain(..=newline);
        }
        if tail.len() > 32 * 1024 {
            return Err(RuntimeError::Startup("oversized debug line".into()));
        }
    }
}

/// Apply non-default page controls with actual protocol operations. Call on each
/// newly created page; unsupported options fail instead of being discarded.
pub async fn apply_page_controls(
    page: &automation::Page,
    options: &crate::config::ContextOptions,
) -> Result<(), RuntimeError> {
    use serde_json::json;
    if options.offline {
        page.execute(
            "Network.emulateNetworkConditions",
            json!({"offline":true,"latency":0,"downloadThroughput":-1,"uploadThroughput":-1}),
        )
        .await?;
    }
    if let Some(enabled) = options.java_script_enabled {
        page.execute(
            "Emulation.setScriptExecutionDisabled",
            json!({"value":!enabled}),
        )
        .await?;
    }
    if options.ignore_https_errors {
        page.execute(
            "Security.setIgnoreCertificateErrors",
            json!({"ignore":true}),
        )
        .await?;
    }
    if options.has_touch {
        page.execute(
            "Emulation.setTouchEmulationEnabled",
            json!({"enabled":true,"maxTouchPoints":1}),
        )
        .await?;
    }
    let mut features = Vec::new();
    if let Some(value) = &options.color_scheme {
        features.push(json!({"name":"prefers-color-scheme","value":value}));
    }
    if let Some(value) = &options.reduced_motion {
        features.push(json!({"name":"prefers-reduced-motion","value":value}));
    }
    if let Some(value) = &options.forced_colors {
        features.push(json!({"name":"forced-colors","value":value}));
    }
    if !features.is_empty() {
        page.execute("Emulation.setEmulatedMedia", json!({"features":features}))
            .await?;
    }
    Ok(())
}

pub fn resolve_navigation_url(value: &str, base_url: Option<&str>) -> Result<String, RuntimeError> {
    match url::Url::parse(value) {
        Ok(url) => Ok(url.to_string()),
        Err(url::ParseError::RelativeUrlWithoutBase) => {
            let base = base_url.ok_or(RuntimeError::Invalid(
                "relative navigation URL requires base_url",
            ))?;
            Ok(url::Url::parse(base)
                .and_then(|base| base.join(value))
                .map_err(|_| RuntimeError::Invalid("invalid base or navigation URL"))?
                .to_string())
        }
        Err(_) => Err(RuntimeError::Invalid("invalid navigation URL")),
    }
}

pub fn is_task_owned_profile(root: &Path, profile: &Path) -> bool {
    profile.parent() == Some(root)
        && profile
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("session-"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_deadline_detaches_reaper_without_releasing_owned_resources() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        struct Ownership(Arc<AtomicBool>);
        impl Drop for Ownership {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let released = Arc::new(AtomicBool::new(false));
        let ownership = Ownership(released.clone());
        let (finish, complete) = oneshot::channel();
        let (done, observed) = oneshot::channel();
        let worker = tokio::spawn(async move {
            let _ = complete.await;
            drop(ownership);
            let _ = done.send(());
            Ok(ShutdownReceipt {
                exit_code: Some(0),
                exited_successfully: true,
                forced: false,
                temporary_profile_removed: true,
                termination_scope: TerminationScope::LeaderOnly,
                termination_verified: false,
            })
        });
        let error = await_shutdown(worker, Duration::from_millis(5), 123)
            .await
            .expect_err("reaper has not confirmed completion");
        assert!(error.cleanup_unverified());
        assert!(!released.load(Ordering::SeqCst));
        finish.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), observed)
            .await
            .unwrap()
            .unwrap();
        assert!(released.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn actor_failure_is_explicitly_unverified_and_preserved_in_launch_error() {
        let worker = tokio::spawn(async { Err(RuntimeError::Worker) });
        let cleanup_error = await_shutdown(worker, Duration::from_secs(1), 456)
            .await
            .expect_err("actor failed to supply a shutdown receipt");
        let error = RuntimeError::LaunchCleanup {
            launch_error: Box::new(RuntimeError::StartupTimeout),
            cleanup_error: Box::new(cleanup_error),
        };
        assert!(error.cleanup_unverified());
        assert!(error.to_string().contains("startup timed out"));
        assert!(error.to_string().contains("cleanup is unverified"));
        assert!(!RuntimeError::Cancelled.cleanup_unverified());
    }
    #[test]
    fn explicit_geoip_settings_avoid_database_and_direct_echo() {
        let mut options = LaunchOptions {
            geoip: true,
            timezone: Some("UTC".into()),
            locale: Some("en-US".into()),
            ..Default::default()
        };
        assert_eq!(geoip_requirements(&options), (false, false));
        options.proxy = Some(crate::config::ProxyConfig::parse("http://127.0.0.1:8080").unwrap());
        assert_eq!(geoip_requirements(&options), (true, false));
        options.locale = None;
        assert_eq!(geoip_requirements(&options), (true, true));
        options.args.push("--lang=de-DE".into());
        assert_eq!(geoip_requirements(&options), (true, false));
        options.timezone = None;
        options
            .args
            .push("--fingerprint-timezone=Europe/Berlin".into());
        options.proxy = None;
        assert_eq!(geoip_requirements(&options), (false, false));
    }
    #[test]
    fn diagnostics_classify_without_copying_private_log_content() {
        let mut diagnostic = StartupDiagnostic::default();
        diagnostic.observe("private_user:private_password@proxy.invalid socket() failed: Operation not permitted (1)");
        assert!(diagnostic.summary().contains("EPERM"));
        assert!(!diagnostic.summary().contains("private"));
        diagnostic.observe("error while loading shared libraries: /private/path");
        assert!(diagnostic.summary().contains("shared library"));
        assert!(!diagnostic.summary().contains("/private"));
    }
}
