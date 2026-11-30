//! Synchronous adapters for the asynchronous browser API.
//!
//! Each connected or launched browser family owns one event-driven executor
//! thread. Contexts, pages and locators retain their parents, so they remain
//! usable after the original browser variable is dropped. Calls from different
//! ordinary threads can run concurrently. No asynchronous handle escapes this
//! module without its executor owner.
//!
//! Blocking operations return [`BlockingError::AsyncContext`] when called from
//! an entered Tokio runtime. Use the asynchronous API there, or call this API
//! from a dedicated `std::thread`. Dropping a handle in an asynchronous context
//! schedules cleanup without blocking that context. Outside Tokio, dropping the
//! last handle waits for cleanup and joins the executor thread. Explicit close
//! methods return cleanup failures; `Drop` cannot return them. If process exit
//! is unverified, the executor remains alive until its lifecycle stream confirms
//! termination or the owning actor exits; it never aborts that actor to meet a
//! shutdown deadline.
//!
//! These adapters implement Rust orchestration. The rendering engine remains
//! the separately selected browser executable.

use crate::{automation, cdp, input, runtime};
use futures_util::FutureExt;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use tokio::sync::{broadcast, mpsc as async_mpsc};

pub use crate::{
    automation::{
        BoundingBox, ContextOptions, Geolocation, LocatorState, NavigationOptions, OriginStorage,
        ScreenshotOptions, StorageEntry, StorageState, StorageStateOptions, Viewport, WaitUntil,
    },
    cdp::CdpOptions,
    config::{HttpCredentials, HttpCredentialsSend},
    humanize::InputPlan,
    input::{InputCancellation, InputRunOptions, InputRunReport, InputStatus},
    runtime::{LaunchReceipt, LaunchRequest, ShutdownReceipt},
};

#[derive(Debug, thiserror::Error)]
pub enum BlockingError {
    #[error(
        "blocking browser calls cannot run inside an entered Tokio runtime; use the async API or a dedicated std::thread"
    )]
    AsyncContext,
    #[error("the blocking browser executor stopped before returning a result")]
    ExecutorStopped,
    #[error("a browser executor operation panicked")]
    OperationPanicked,
    #[error("this managed browser has already been closed")]
    Closed,
    #[error("could not start the blocking browser executor: {0}")]
    ExecutorStart(#[source] std::io::Error),
    #[error(transparent)]
    Automation(#[from] automation::AutomationError),
    #[error(transparent)]
    Cdp(#[from] cdp::CdpError),
    #[error(transparent)]
    Runtime(#[from] runtime::RuntimeError),
    #[error(transparent)]
    Input(#[from] input::InputError),
}

pub type Result<T> = std::result::Result<T, BlockingError>;
type Job = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

enum Command {
    Run(Job),
    Cleanup(Job),
}

enum WorkerEvent {
    Quarantined,
    Exited,
}

struct WorkerStatus {
    quarantined: AtomicUsize,
    events: mpsc::Sender<WorkerEvent>,
}

struct Quarantine(Arc<WorkerStatus>);
impl Quarantine {
    fn new(status: Arc<WorkerStatus>) -> Self {
        status.quarantined.fetch_add(1, Ordering::AcqRel);
        let _ = status.events.send(WorkerEvent::Quarantined);
        Self(status)
    }
}
impl Drop for Quarantine {
    fn drop(&mut self) {
        self.0.quarantined.fetch_sub(1, Ordering::AcqRel);
    }
}

struct WorkerExit(mpsc::Sender<WorkerEvent>);
impl Drop for WorkerExit {
    fn drop(&mut self) {
        let _ = self.0.send(WorkerEvent::Exited);
    }
}

struct Executor {
    sender: Option<async_mpsc::UnboundedSender<Command>>,
    worker: Option<thread::JoinHandle<()>>,
    events: Mutex<mpsc::Receiver<WorkerEvent>>,
    status: Arc<WorkerStatus>,
}

fn ensure_blocking_context() -> Result<()> {
    if tokio::runtime::Handle::try_current().is_ok() {
        Err(BlockingError::AsyncContext)
    } else {
        Ok(())
    }
}

impl Executor {
    fn new() -> Result<Arc<Self>> {
        ensure_blocking_context()?;
        let (sender, receiver) = async_mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (events_tx, events_rx) = mpsc::channel();
        let status = Arc::new(WorkerStatus {
            quarantined: AtomicUsize::new(0),
            events: events_tx.clone(),
        });
        let worker = thread::Builder::new()
            .name("noxviola-blocking".into())
            .spawn(move || {
                let _exit = WorkerExit(events_tx);
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                if ready_tx.send(Ok(())).is_err() {
                    return;
                }
                runtime.block_on(worker_loop(receiver));
            })
            .map_err(BlockingError::ExecutorStart)?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Arc::new(Self {
                sender: Some(sender),
                worker: Some(worker),
                events: Mutex::new(events_rx),
                status,
            })),
            result => {
                drop(sender);
                let _ = worker.join();
                match result {
                    Ok(Err(error)) => Err(BlockingError::ExecutorStart(error)),
                    _ => Err(BlockingError::ExecutorStopped),
                }
            }
        }
    }

    fn call<T, E, F>(&self, future: F) -> Result<T>
    where
        T: Send + 'static,
        E: Into<BlockingError> + Send + 'static,
        F: Future<Output = std::result::Result<T, E>> + Send + 'static,
    {
        self.call_job(move |result| {
            Box::pin(async move {
                let value = future.await.map_err(Into::into);
                let _ = result.send(value);
            })
        })
    }

    fn call_job<T, F>(&self, make_job: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(mpsc::SyncSender<Result<T>>) -> Job,
    {
        ensure_blocking_context()?;
        let (result_tx, result_rx) = mpsc::sync_channel(1);
        let panic_tx = result_tx.clone();
        let job = make_job(result_tx);
        let guarded = Box::pin(async move {
            if AssertUnwindSafe(job).catch_unwind().await.is_err() {
                let _ = panic_tx.send(Err(BlockingError::OperationPanicked));
            }
        });
        self.sender
            .as_ref()
            .ok_or(BlockingError::ExecutorStopped)?
            .send(Command::Run(guarded))
            .map_err(|_| BlockingError::ExecutorStopped)?;
        result_rx
            .recv()
            .map_err(|_| BlockingError::ExecutorStopped)?
    }

    fn cleanup(&self, future: impl Future<Output = ()> + Send + 'static) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(Command::Cleanup(Box::pin(async move {
                let _ = AssertUnwindSafe(future).catch_unwind().await;
            })));
        }
    }
}

async fn worker_loop(mut receiver: async_mpsc::UnboundedReceiver<Command>) {
    let mut calls = tokio::task::JoinSet::new();
    let mut cleanup: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        tokio::select! {
            command = receiver.recv() => match command {
                Some(Command::Run(job)) => { calls.spawn(job); }
                Some(Command::Cleanup(job)) => {
                    let preceding = cleanup.take();
                    cleanup = Some(tokio::spawn(async move {
                        if let Some(preceding) = preceding { let _ = preceding.await; }
                        job.await;
                    }));
                }
                None => break,
            },
            _ = calls.join_next(), if !calls.is_empty() => {},
        }
    }
    while calls.join_next().await.is_some() {}
    if let Some(cleanup) = cleanup {
        let _ = cleanup.await;
    }
}

impl Drop for Executor {
    fn drop(&mut self) {
        // No job owns this sender. Closing it drains all queued work and cleanup
        // before worker_loop returns; there is no timer or idle polling loop.
        self.sender.take();
        let Some(worker) = self.worker.take() else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_ok()
            || worker.thread().id() == thread::current().id()
        {
            // The owned thread drains and exits by itself. Joining here could
            // deadlock an async server running on this caller's Tokio thread.
            return;
        }
        let events = self.events.get_mut().unwrap_or_else(|e| e.into_inner());
        loop {
            match events.recv() {
                Ok(WorkerEvent::Exited) | Err(_) => {
                    let _ = worker.join();
                    break;
                }
                Ok(WorkerEvent::Quarantined) => {
                    if self.status.quarantined.load(Ordering::Acquire) != 0 {
                        // Explicit close reports the error. Retaining this
                        // executor preserves the live process actor's lease.
                        break;
                    }
                }
            }
        }
    }
}

struct ProcessLifecycle {
    events: broadcast::Receiver<runtime::ProcessEvent>,
    relay: Option<tokio::task::JoinHandle<()>>,
}

impl ProcessLifecycle {
    fn install(request: &mut LaunchRequest) -> Self {
        let previous = request.lifecycle.take();
        let (sender, events) = broadcast::channel(8);
        let relay = previous.map(|previous| {
            let mut incoming = sender.subscribe();
            tokio::spawn(async move {
                loop {
                    match incoming.recv().await {
                        Ok(event) => {
                            let stopped = matches!(event, runtime::ProcessEvent::Stopped { .. });
                            let _ = previous.send(event);
                            if stopped {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            })
        });
        request.lifecycle = Some(sender);
        Self { events, relay }
    }

    async fn finish(mut self) {
        loop {
            match self.events.recv().await {
                Ok(runtime::ProcessEvent::Stopped { .. })
                | Err(broadcast::error::RecvError::Closed) => break,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            }
        }
        if let Some(relay) = self.relay.take() {
            let _ = relay.await;
        }
    }
}

struct ManagedResource {
    browser: runtime::ManagedBrowser,
    lifecycle: ProcessLifecycle,
}

struct ManagedOwner {
    resource: Mutex<Option<ManagedResource>>,
    executor: Arc<Executor>,
}

impl Drop for ManagedOwner {
    fn drop(&mut self) {
        let resource = self
            .resource
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(resource) = resource {
            let status = self.executor.status.clone();
            self.executor.cleanup(async move {
                let result = resource.browser.close_with_report().await;
                let _retained = result
                    .as_ref()
                    .err()
                    .filter(|error| error.cleanup_unverified())
                    .map(|_| Quarantine::new(status));
                resource.lifecycle.finish().await;
            });
        }
    }
}

/// An owned browser process. Descendant handles retain the process and executor.
#[derive(Clone)]
pub struct ManagedBrowser {
    owner: Arc<ManagedOwner>,
    browser: Browser,
    context: Context,
    receipt: LaunchReceipt,
}

impl std::fmt::Debug for ManagedBrowser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedBrowser")
            .field("process_id", &self.receipt.process_id)
            .field("persistent", &self.receipt.persistent)
            .finish_non_exhaustive()
    }
}

/// Launch using the same configuration and cleanup contract as the async runtime.
pub fn launch(request: LaunchRequest) -> Result<ManagedBrowser> {
    ManagedBrowser::launch(request)
}

impl ManagedBrowser {
    pub fn launch(mut request: LaunchRequest) -> Result<Self> {
        let executor = Executor::new()?;
        let status = executor.status.clone();
        let resource = executor.call_job(move |result| {
            Box::pin(async move {
                let lifecycle = ProcessLifecycle::install(&mut request);
                match runtime::launch(request).await {
                    Ok(browser) => {
                        let _ = result.send(Ok(ManagedResource { browser, lifecycle }));
                    }
                    Err(error) => {
                        let retained = error.cleanup_unverified().then(|| Quarantine::new(status));
                        if retained.is_some() {
                            let _ = result.send(Err(BlockingError::Runtime(error)));
                            lifecycle.finish().await;
                        } else {
                            lifecycle.finish().await;
                            let _ = result.send(Err(BlockingError::Runtime(error)));
                        }
                    }
                }
            })
        })?;
        let receipt = resource.browser.receipt().clone();
        let raw_browser = resource.browser.browser().clone();
        let raw_context = resource.browser.context().clone();
        let owner = Arc::new(ManagedOwner {
            resource: Mutex::new(Some(resource)),
            executor: executor.clone(),
        });
        let browser = Browser::wrap(raw_browser, executor, Some(owner.clone()));
        let context = Context::wrap(raw_context, browser.clone());
        Ok(Self {
            owner,
            browser,
            context,
            receipt,
        })
    }

    pub fn browser(&self) -> Browser {
        self.browser.clone()
    }

    pub fn context(&self) -> Context {
        self.context.clone()
    }

    pub fn receipt(&self) -> &LaunchReceipt {
        &self.receipt
    }

    pub fn close_with_report(&self) -> Result<ShutdownReceipt> {
        self.close_using(runtime::ManagedBrowser::close_with_report)
    }

    pub fn close(&self) -> Result<()> {
        self.close_using(runtime::ManagedBrowser::close)
    }

    fn close_using<T, F, G>(&self, close: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(runtime::ManagedBrowser) -> G + Send + 'static,
        G: Future<Output = std::result::Result<T, runtime::RuntimeError>> + Send + 'static,
    {
        ensure_blocking_context()?;
        let resource = self
            .owner
            .resource
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or(BlockingError::Closed)?;
        let status = self.owner.executor.status.clone();
        self.owner.executor.call_job(move |result| {
            Box::pin(async move {
                let closed = close(resource.browser).await;
                let retained = closed
                    .as_ref()
                    .err()
                    .filter(|error| error.cleanup_unverified())
                    .map(|_| Quarantine::new(status));
                if retained.is_some() {
                    let _ = result.send(closed.map_err(BlockingError::Runtime));
                    resource.lifecycle.finish().await;
                } else {
                    resource.lifecycle.finish().await;
                    let _ = result.send(closed.map_err(BlockingError::Runtime));
                }
            })
        })
    }
}

struct BrowserOwner {
    browser: Option<automation::Browser>,
    executor: Arc<Executor>,
    managed: Option<Arc<ManagedOwner>>,
}
impl Drop for BrowserOwner {
    fn drop(&mut self) {
        if let Some(browser) = self.browser.take() {
            let owned_process = self.managed.is_some();
            self.executor.cleanup(async move {
                if !owned_process {
                    browser.disconnect();
                    browser.client().wait_closed().await;
                }
                drop(browser);
            });
        }
    }
}

/// A CDP connection. Dropping its last handle disconnects an attached browser;
/// [`Browser::close`] explicitly requests that browser process to close.
#[derive(Clone)]
pub struct Browser {
    owner: Arc<BrowserOwner>,
}
impl std::fmt::Debug for Browser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Browser")
            .field("closed", &self.is_closed())
            .finish()
    }
}
impl Browser {
    fn wrap(
        browser: automation::Browser,
        executor: Arc<Executor>,
        managed: Option<Arc<ManagedOwner>>,
    ) -> Self {
        Self {
            owner: Arc::new(BrowserOwner {
                browser: Some(browser),
                executor,
                managed,
            }),
        }
    }
    fn raw(&self) -> automation::Browser {
        self.owner
            .browser
            .as_ref()
            .expect("live browser owner")
            .clone()
    }
    pub fn connect(endpoint: &str) -> Result<Self> {
        Self::connect_with_options(endpoint, CdpOptions::default())
    }
    pub fn connect_with_options(endpoint: &str, options: CdpOptions) -> Result<Self> {
        let executor = Executor::new()?;
        let endpoint = endpoint.to_owned();
        let browser = executor.call(async move {
            automation::Browser::connect_with_options(&endpoint, options).await
        })?;
        Ok(Self::wrap(browser, executor, None))
    }
    pub fn is_closed(&self) -> bool {
        self.owner
            .browser
            .as_ref()
            .expect("live browser owner")
            .client()
            .is_closed()
    }
    pub fn version(&self) -> Result<Value> {
        let browser = self.raw();
        self.owner
            .executor
            .call(async move { browser.version().await })
    }
    pub fn targets(&self) -> Result<Vec<Value>> {
        let browser = self.raw();
        self.owner
            .executor
            .call(async move { browser.targets().await })
    }
    pub fn execute(&self, method: &str, params: Value) -> Result<Value> {
        let browser = self.raw();
        let method = method.to_owned();
        self.owner
            .executor
            .call(async move { browser.client().execute(&method, params, None).await })
    }
    pub fn new_context(&self, options: ContextOptions) -> Result<Context> {
        let browser = self.raw();
        let context = self
            .owner
            .executor
            .call(async move { browser.new_context(options).await })?;
        Ok(Context::wrap(context, self.clone()))
    }
    pub fn default_context(&self, options: ContextOptions) -> Result<Context> {
        let browser = self.raw();
        let context = self
            .owner
            .executor
            .call(async move { browser.default_context(options).await })?;
        Ok(Context::wrap(context, self.clone()))
    }
    pub fn close(&self) -> Result<()> {
        let browser = self.raw();
        self.owner
            .executor
            .call(async move { browser.close().await })
    }
    pub fn disconnect(&self) -> Result<()> {
        let browser = self.raw();
        self.owner.executor.call(async move {
            browser.disconnect();
            browser.client().wait_closed().await;
            Ok::<_, BlockingError>(())
        })
    }
}

struct ContextOwner {
    context: Option<automation::Context>,
    browser: Browser,
    pages: Mutex<HashMap<String, Weak<PageOwner>>>,
}
impl Drop for ContextOwner {
    fn drop(&mut self) {
        if let Some(context) = self.context.take() {
            self.browser.owner.executor.cleanup(async move {
                let _ = context.close().await;
            });
        }
    }
}

#[derive(Clone)]
pub struct Context {
    owner: Arc<ContextOwner>,
}
impl std::fmt::Debug for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Context")
            .field("id", &self.id())
            .finish_non_exhaustive()
    }
}
impl Context {
    fn wrap(context: automation::Context, browser: Browser) -> Self {
        Self {
            owner: Arc::new(ContextOwner {
                context: Some(context),
                browser,
                pages: Mutex::new(HashMap::new()),
            }),
        }
    }
    fn raw(&self) -> automation::Context {
        self.owner
            .context
            .as_ref()
            .expect("live context owner")
            .clone()
    }
    fn executor(&self) -> &Arc<Executor> {
        &self.owner.browser.owner.executor
    }
    pub fn id(&self) -> Option<String> {
        self.raw().id().map(str::to_owned)
    }
    /// An owned snapshot of the actual context controls. Credentials remain
    /// redacted in Debug; explicit serialization includes them.
    pub fn options(&self) -> ContextOptions {
        self.raw().options().clone()
    }
    pub fn browser(&self) -> Browser {
        self.owner.browser.clone()
    }
    pub fn new_page(&self) -> Result<Page> {
        let context = self.raw();
        let page = self
            .executor()
            .call(async move { context.new_page().await })?;
        Ok(Page::wrap(page, self.clone()))
    }
    pub fn pages(&self) -> Result<Vec<Page>> {
        let context = self.raw();
        let pages = self
            .executor()
            .call(async move { Ok::<_, BlockingError>(context.pages()) })?;
        Ok(pages
            .into_iter()
            .map(|page| Page::wrap(page, self.clone()))
            .collect())
    }
    pub fn grant_permissions(&self, permissions: &[String], origin: Option<&str>) -> Result<()> {
        let context = self.raw();
        let permissions = permissions.to_owned();
        let origin = origin.map(str::to_owned);
        self.executor().call(async move {
            context
                .grant_permissions(&permissions, origin.as_deref())
                .await
        })
    }
    pub fn clear_permissions(&self) -> Result<()> {
        let context = self.raw();
        self.executor()
            .call(async move { context.clear_permissions().await })
    }
    pub fn cookies(&self) -> Result<Vec<Value>> {
        let context = self.raw();
        self.executor().call(async move { context.cookies().await })
    }
    pub fn add_cookies(&self, cookies: &[Value]) -> Result<()> {
        let context = self.raw();
        let cookies = cookies.to_owned();
        self.executor()
            .call(async move { context.add_cookies(&cookies).await })
    }
    pub fn clear_cookies(&self) -> Result<()> {
        let context = self.raw();
        self.executor()
            .call(async move { context.clear_cookies().await })
    }
    pub fn storage_state(&self) -> Result<StorageState> {
        let context = self.raw();
        self.executor()
            .call(async move { context.storage_state().await })
    }
    pub fn storage_state_with_options(&self, options: StorageStateOptions) -> Result<StorageState> {
        let context = self.raw();
        self.executor()
            .call(async move { context.storage_state_with_options(options).await })
    }
    pub fn restore_storage_state(&self, state: &StorageState) -> Result<()> {
        let context = self.raw();
        let state = state.clone();
        self.executor()
            .call(async move { context.restore_storage_state(&state).await })
    }
    pub fn save_storage_state(&self, path: impl AsRef<Path>) -> Result<()> {
        let context = self.raw();
        let path = path.as_ref().to_owned();
        self.executor()
            .call(async move { context.storage_state().await?.write(path).await })
    }
    pub fn save_storage_state_with_options(
        &self,
        path: impl AsRef<Path>,
        options: StorageStateOptions,
    ) -> Result<()> {
        let context = self.raw();
        let path = path.as_ref().to_owned();
        self.executor().call(async move {
            context
                .storage_state_with_options(options)
                .await?
                .write(path)
                .await
        })
    }
    pub fn load_storage_state(&self, path: impl AsRef<Path>) -> Result<()> {
        let context = self.raw();
        let path = path.as_ref().to_owned();
        self.executor().call(async move {
            context
                .restore_storage_state(&StorageState::read(path).await?)
                .await
        })
    }
    pub fn set_download_directory(&self, path: impl AsRef<Path>) -> Result<()> {
        let context = self.raw();
        let path = path.as_ref().to_owned();
        self.executor()
            .call(async move { context.set_download_directory(path).await })
    }
    pub fn close(&self) -> Result<()> {
        let context = self.raw();
        self.executor().call(async move { context.close().await })
    }
}

struct PageOwner {
    page: Option<automation::Page>,
    context: Context,
}
impl Drop for PageOwner {
    fn drop(&mut self) {
        if let Some(page) = self.page.take() {
            self.context.executor().cleanup(async move {
                let _ = page.close().await;
            });
        }
    }
}

#[derive(Clone)]
pub struct Page {
    owner: Arc<PageOwner>,
}
impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Page")
            .field("target_id", &self.target_id())
            .finish_non_exhaustive()
    }
}
impl Page {
    fn wrap(page: automation::Page, context: Context) -> Self {
        let key = page.target_id().to_owned();
        let mut pages = context
            .owner
            .pages
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(owner) = pages.get(&key).and_then(Weak::upgrade) {
            return Self { owner };
        }
        pages.retain(|_, owner| owner.strong_count() > 0);
        let owner = Arc::new(PageOwner {
            page: Some(page),
            context: context.clone(),
        });
        pages.insert(key, Arc::downgrade(&owner));
        Self { owner }
    }
    fn raw(&self) -> automation::Page {
        self.owner.page.as_ref().expect("live page owner").clone()
    }
    fn executor(&self) -> &Arc<Executor> {
        self.owner.context.executor()
    }
    pub fn target_id(&self) -> String {
        self.raw().target_id().to_owned()
    }
    pub fn session_id(&self) -> String {
        self.raw().session_id().to_owned()
    }
    pub fn context(&self) -> Context {
        self.owner.context.clone()
    }
    pub fn execute(&self, method: &str, params: Value) -> Result<Value> {
        let page = self.raw();
        let method = method.to_owned();
        self.executor()
            .call(async move { page.execute(&method, params).await })
    }
    pub fn goto(&self, url: &str) -> Result<Value> {
        self.goto_with_options(url, NavigationOptions::default())
    }
    pub fn goto_with_options(&self, url: &str, options: NavigationOptions) -> Result<Value> {
        let page = self.raw();
        let url = url.to_owned();
        self.executor()
            .call(async move { page.goto_with_options(&url, options).await })
    }
    pub fn evaluate(&self, expression: &str) -> Result<Value> {
        let page = self.raw();
        let expression = expression.to_owned();
        self.executor()
            .call(async move { page.evaluate(&expression).await })
    }
    pub fn evaluate_isolated(&self, expression: &str) -> Result<Value> {
        let page = self.raw();
        let expression = expression.to_owned();
        self.executor()
            .call(async move { page.evaluate_isolated(&expression).await })
    }
    pub fn title(&self) -> Result<String> {
        let page = self.raw();
        self.executor().call(async move { page.title().await })
    }
    pub fn content(&self) -> Result<String> {
        let page = self.raw();
        self.executor().call(async move { page.content().await })
    }
    pub fn set_content(&self, html: &str) -> Result<()> {
        let page = self.raw();
        let html = html.to_owned();
        self.executor()
            .call(async move { page.set_content(&html).await })
    }
    pub fn screenshot(&self, options: ScreenshotOptions) -> Result<Vec<u8>> {
        let page = self.raw();
        self.executor()
            .call(async move { page.screenshot(options).await })
    }
    pub fn pdf(&self, options: Value) -> Result<Vec<u8>> {
        let page = self.raw();
        self.executor().call(async move { page.pdf(options).await })
    }
    pub fn set_viewport(&self, viewport: &Viewport) -> Result<()> {
        let page = self.raw();
        let viewport = viewport.clone();
        self.executor()
            .call(async move { page.set_viewport(&viewport).await })
    }
    pub fn set_timezone(&self, timezone: &str) -> Result<()> {
        let page = self.raw();
        let timezone = timezone.to_owned();
        self.executor()
            .call(async move { page.set_timezone(&timezone).await })
    }
    pub fn set_locale(&self, locale: &str) -> Result<()> {
        let page = self.raw();
        let locale = locale.to_owned();
        self.executor()
            .call(async move { page.set_locale(&locale).await })
    }
    pub fn set_extra_http_headers(&self, headers: &BTreeMap<String, String>) -> Result<()> {
        let page = self.raw();
        let headers = headers.clone();
        self.executor()
            .call(async move { page.set_extra_http_headers(&headers).await })
    }
    pub fn set_offline(&self, offline: bool) -> Result<()> {
        let page = self.raw();
        self.executor()
            .call(async move { page.set_offline(offline).await })
    }
    pub fn mouse_move(&self, x: f64, y: f64) -> Result<()> {
        let page = self.raw();
        self.executor()
            .call(async move { page.mouse_move(x, y).await })
    }
    pub fn mouse_click(&self, x: f64, y: f64, button: &str, count: u8) -> Result<()> {
        let page = self.raw();
        let button = button.to_owned();
        self.executor()
            .call(async move { page.mouse_click(x, y, &button, count).await })
    }
    pub fn scroll(&self, x: f64, y: f64, delta_x: f64, delta_y: f64) -> Result<()> {
        let page = self.raw();
        self.executor()
            .call(async move { page.scroll(x, y, delta_x, delta_y).await })
    }
    pub fn insert_text(&self, text: &str) -> Result<()> {
        let page = self.raw();
        let text = text.to_owned();
        self.executor()
            .call(async move { page.insert_text(&text).await })
    }
    pub fn key_event(&self, event: Value) -> Result<()> {
        let page = self.raw();
        self.executor()
            .call(async move { page.key_event(event).await })
    }
    pub fn press(&self, key: &str) -> Result<()> {
        let page = self.raw();
        let key = key.to_owned();
        self.executor().call(async move { page.press(&key).await })
    }
    pub fn run_input_plan(&self, plan: &InputPlan) -> Result<InputRunReport> {
        self.run_input_plan_with_options(plan, InputRunOptions::default(), None)
    }
    pub fn run_input_plan_cancellable(
        &self,
        plan: &InputPlan,
        cancellation: &InputCancellation,
    ) -> Result<InputRunReport> {
        self.run_input_plan_with_options(plan, InputRunOptions::default(), Some(cancellation))
    }
    pub fn run_input_plan_with_options(
        &self,
        plan: &InputPlan,
        options: InputRunOptions,
        cancellation: Option<&InputCancellation>,
    ) -> Result<InputRunReport> {
        let page = self.raw();
        let plan = plan.clone();
        let cancellation = cancellation.cloned();
        self.executor().call(async move {
            page.run_input_plan_with_options(&plan, options, cancellation.as_ref())
                .await
        })
    }
    pub fn input_status(&self) -> Result<InputStatus> {
        let page = self.raw();
        self.executor()
            .call(async move { Ok::<_, BlockingError>(page.input_status().await) })
    }
    pub fn locator(&self, selector: impl Into<String>) -> Locator {
        Locator {
            locator: self.raw().locator(selector),
            page: self.clone(),
        }
    }
    pub fn close(&self) -> Result<()> {
        let page = self.raw();
        self.executor().call(async move { page.close().await })
    }
}

#[derive(Debug, Clone)]
pub struct Locator {
    // Drop the async locator before its page owner, which retains the executor
    // and schedules final asynchronous cleanup.
    locator: automation::Locator,
    page: Page,
}
impl Locator {
    fn raw(&self) -> automation::Locator {
        self.locator.clone()
    }
    fn invoke<T, F, G>(&self, call: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(automation::Locator) -> G + Send + 'static,
        G: Future<Output = automation::Result<T>> + Send + 'static,
    {
        let locator = self.raw();
        self.page
            .executor()
            .call(async move { call(locator).await })
    }
    pub fn page(&self) -> Page {
        self.page.clone()
    }
    pub fn locator(&self, selector: impl Into<String>) -> Self {
        Self {
            locator: self.locator.locator(selector),
            page: self.page.clone(),
        }
    }
    pub fn nth(&self, index: usize) -> Self {
        Self {
            locator: self.locator.nth(index),
            page: self.page.clone(),
        }
    }
    pub fn first(&self) -> Self {
        Self {
            locator: self.locator.first(),
            page: self.page.clone(),
        }
    }
    pub fn last(&self) -> Self {
        Self {
            locator: self.locator.last(),
            page: self.page.clone(),
        }
    }
    pub fn filter_text(&self, text: impl Into<String>, exact: bool) -> Self {
        Self {
            locator: self.locator.filter_text(text, exact),
            page: self.page.clone(),
        }
    }
    pub fn all(&self) -> Result<Vec<Self>> {
        let locators = self.invoke(|locator| async move { locator.all().await })?;
        Ok(locators
            .into_iter()
            .map(|locator| Self {
                locator,
                page: self.page.clone(),
            })
            .collect())
    }
    pub fn inner_text(&self) -> Result<String> {
        self.invoke(|locator| async move { locator.inner_text().await })
    }
    pub fn input_value(&self) -> Result<String> {
        self.invoke(|locator| async move { locator.input_value().await })
    }
    pub fn all_text_contents(&self) -> Result<Vec<String>> {
        self.invoke(|locator| async move { locator.all_text_contents().await })
    }
    pub fn is_visible(&self) -> Result<bool> {
        self.invoke(|locator| async move { locator.is_visible().await })
    }
    pub fn is_hidden(&self) -> Result<bool> {
        self.invoke(|locator| async move { locator.is_hidden().await })
    }
    pub fn is_enabled(&self) -> Result<bool> {
        self.invoke(|locator| async move { locator.is_enabled().await })
    }
    pub fn is_disabled(&self) -> Result<bool> {
        self.invoke(|locator| async move { locator.is_disabled().await })
    }
    pub fn is_editable(&self) -> Result<bool> {
        self.invoke(|locator| async move { locator.is_editable().await })
    }
    pub fn is_checked(&self) -> Result<bool> {
        self.invoke(|locator| async move { locator.is_checked().await })
    }
    pub fn bounding_box(&self) -> Result<Option<BoundingBox>> {
        self.invoke(|locator| async move { locator.bounding_box().await })
    }
    pub fn hover(&self) -> Result<()> {
        self.invoke(|locator| async move { locator.hover().await })
    }
    pub fn dblclick(&self) -> Result<()> {
        self.invoke(|locator| async move { locator.dblclick().await })
    }
    pub fn focus(&self) -> Result<()> {
        self.invoke(|locator| async move { locator.focus().await })
    }
    pub fn blur(&self) -> Result<()> {
        self.invoke(|locator| async move { locator.blur().await })
    }
    pub fn clear(&self) -> Result<()> {
        self.invoke(|locator| async move { locator.clear().await })
    }
    pub fn select_text(&self) -> Result<()> {
        self.invoke(|locator| async move { locator.select_text().await })
    }
    pub fn scroll_into_view(&self) -> Result<()> {
        self.invoke(|locator| async move { locator.scroll_into_view().await })
    }
    pub fn evaluate(&self, function: &str, argument: Value) -> Result<Value> {
        let function = function.to_owned();
        self.invoke(|locator| async move { locator.evaluate(&function, argument).await })
    }
    pub fn evaluate_all(&self, function: &str, argument: Value) -> Result<Value> {
        let function = function.to_owned();
        self.invoke(|locator| async move { locator.evaluate_all(&function, argument).await })
    }
    pub fn dispatch_event(&self, event: &str, init: Value) -> Result<()> {
        let event = event.to_owned();
        self.invoke(|locator| async move { locator.dispatch_event(&event, init).await })
    }
    pub fn set_input_files(&self, files: &[PathBuf]) -> Result<()> {
        let files = files.to_owned();
        self.invoke(|locator| async move { locator.set_input_files(&files).await })
    }
    pub fn wait_for(&self, state: LocatorState, timeout: Duration) -> Result<()> {
        self.invoke(move |locator| async move { locator.wait_for(state, timeout).await })
    }
    pub fn count(&self) -> Result<u64> {
        let locator = self.raw();
        self.page
            .executor()
            .call(async move { locator.count().await })
    }
    pub fn text_content(&self) -> Result<Option<String>> {
        let locator = self.raw();
        self.page
            .executor()
            .call(async move { locator.text_content().await })
    }
    pub fn attribute(&self, name: &str) -> Result<Option<String>> {
        let locator = self.raw();
        let name = name.to_owned();
        self.page
            .executor()
            .call(async move { locator.attribute(&name).await })
    }
    pub fn click(&self) -> Result<()> {
        let locator = self.raw();
        self.page
            .executor()
            .call(async move { locator.click().await })
    }
    pub fn fill(&self, value: &str) -> Result<()> {
        let locator = self.raw();
        let value = value.to_owned();
        self.page
            .executor()
            .call(async move { locator.fill(&value).await })
    }
    pub fn type_text(&self, text: &str) -> Result<()> {
        let locator = self.raw();
        let text = text.to_owned();
        self.page
            .executor()
            .call(async move { locator.type_text(&text).await })
    }
    pub fn press(&self, key: &str) -> Result<()> {
        let locator = self.raw();
        let key = key.to_owned();
        self.page
            .executor()
            .call(async move { locator.press(&key).await })
    }
    pub fn select_option(&self, values: &[String]) -> Result<Vec<String>> {
        let locator = self.raw();
        let values = values.to_owned();
        self.page
            .executor()
            .call(async move { locator.select_option(&values).await })
    }
    pub fn set_checked(&self, checked: bool) -> Result<()> {
        let locator = self.raw();
        self.page
            .executor()
            .call(async move { locator.set_checked(checked).await })
    }
    pub fn wait_for_attached(&self, timeout: Duration) -> Result<()> {
        let locator = self.raw();
        self.page
            .executor()
            .call(async move { locator.wait_for_attached(timeout).await })
    }
}

pub fn read_storage_state(path: impl AsRef<Path>) -> Result<StorageState> {
    let executor = Executor::new()?;
    let path = path.as_ref().to_owned();
    executor.call(async move { StorageState::read(path).await })
}

pub fn write_storage_state(state: &StorageState, path: impl AsRef<Path>) -> Result<()> {
    let executor = Executor::new()?;
    let path = path.as_ref().to_owned();
    let state = state.clone();
    executor.call(async move { state.write(path).await })
}
