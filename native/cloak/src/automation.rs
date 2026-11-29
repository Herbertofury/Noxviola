//! Browser/context/page automation over a real CDP connection.
//!
//! Contexts are separate browser storage partitions. Emulation commands are
//! explicit compatibility controls, not source-level fingerprint protection.
//! A CDP-compatible browser executable remains a separate engine dependency.

use crate::cdp::{CdpClient, CdpError, CdpOptions};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[derive(Debug, thiserror::Error)]
pub enum AutomationError {
    #[error(transparent)]
    Cdp(#[from] CdpError),
    #[error("invalid automation option: {0}")]
    InvalidOption(String),
    #[error("browser context or page is closed")]
    Closed,
    #[error("page navigation failed: {0}")]
    Navigation(String),
    #[error("JavaScript evaluation failed: {0}")]
    Evaluation(String),
    #[error("input execution failed: {0}")]
    Input(String),
    #[error("invalid engine response: {0}")]
    InvalidResponse(String),
    #[error("storage-state I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid storage-state JSON: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, AutomationError>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
    #[serde(default = "one")]
    pub device_scale_factor: f64,
    #[serde(default)]
    pub mobile: bool,
}
fn one() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Geolocation {
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default = "one")]
    pub accuracy: f64,
}

/// Browser-context controls. `None` viewport preserves the actual window's
/// dimensions, matching CloakBrowser's no-viewport default.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContextOptions {
    /// A credential-free HTTP/HTTPS/SOCKS proxy URL. Use the launcher proxy
    /// gateway for credentials instead of exposing them through argv or logs.
    pub proxy_server: Option<String>,
    pub proxy_bypass_list: Option<String>,
    pub viewport: Option<Viewport>,
    pub device_scale_factor: Option<f64>,
    pub is_mobile: bool,
    pub user_agent: Option<String>,
    pub locale: Option<String>,
    pub timezone: Option<String>,
    pub color_scheme: Option<String>,
    pub geolocation: Option<Geolocation>,
    pub permissions: Vec<String>,
    pub extra_http_headers: BTreeMap<String, String>,
    pub storage_state: Option<StorageState>,
    pub offline: bool,
    /// None preserves the engine default; Some(false) disables page scripts.
    pub java_script_enabled: Option<bool>,
    pub ignore_https_errors: bool,
    pub has_touch: Option<bool>,
    pub reduced_motion: Option<String>,
    pub forced_colors: Option<String>,
    pub bypass_csp: bool,
    pub bypass_service_workers: bool,
    pub base_url: Option<String>,
}

impl std::fmt::Debug for ContextOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContextOptions")
            .field("has_proxy", &self.proxy_server.is_some())
            .field("viewport", &self.viewport)
            .field("header_count", &self.extra_http_headers.len())
            .field("has_storage_state", &self.storage_state.is_some())
            .field("offline", &self.offline)
            .field("java_script_enabled", &self.java_script_enabled)
            .finish_non_exhaustive()
    }
}

impl ContextOptions {
    pub fn validate(&self) -> Result<()> {
        if self
            .device_scale_factor
            .is_some_and(|scale| !scale.is_finite() || scale <= 0.0)
        {
            return Err(AutomationError::InvalidOption(
                "device_scale_factor must be finite and positive".into(),
            ));
        }
        if let Some(viewport) = &self.viewport
            && (viewport.width == 0
                || viewport.height == 0
                || !viewport.device_scale_factor.is_finite()
                || viewport.device_scale_factor <= 0.0)
        {
            return Err(AutomationError::InvalidOption(
                "viewport dimensions and scale must be positive".into(),
            ));
        }
        if let Some(geo) = &self.geolocation
            && (!geo.latitude.is_finite()
                || !geo.longitude.is_finite()
                || !geo.accuracy.is_finite()
                || !(-90.0..=90.0).contains(&geo.latitude)
                || !(-180.0..=180.0).contains(&geo.longitude)
                || geo.accuracy < 0.0)
        {
            return Err(AutomationError::InvalidOption(
                "invalid geolocation coordinates or accuracy".into(),
            ));
        }
        if let Some(scheme) = &self.color_scheme
            && !matches!(scheme.as_str(), "light" | "dark" | "no-preference")
        {
            return Err(AutomationError::InvalidOption(
                "color_scheme must be light, dark, or no-preference".into(),
            ));
        }
        if self
            .reduced_motion
            .as_deref()
            .is_some_and(|value| !matches!(value, "reduce" | "no-preference"))
        {
            return Err(AutomationError::InvalidOption(
                "reduced_motion must be reduce or no-preference".into(),
            ));
        }
        if self
            .forced_colors
            .as_deref()
            .is_some_and(|value| !matches!(value, "active" | "none"))
        {
            return Err(AutomationError::InvalidOption(
                "forced_colors must be active or none".into(),
            ));
        }
        if let Some(base_url) = &self.base_url {
            let url = url::Url::parse(base_url)
                .map_err(|_| AutomationError::InvalidOption("invalid base URL".into()))?;
            if url.cannot_be_a_base() {
                return Err(AutomationError::InvalidOption(
                    "base URL cannot resolve relative paths".into(),
                ));
            }
        }
        if let Some(server) = &self.proxy_server {
            let url = url::Url::parse(server)
                .map_err(|_| AutomationError::InvalidOption("invalid context proxy URL".into()))?;
            if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
                || url.host().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(AutomationError::InvalidOption("context proxy must be credential-free HTTP/HTTPS/SOCKS5; use the proxy gateway for authentication".into()));
            }
        }
        for (name, value) in &self.extra_http_headers {
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
                || value.contains(['\r', '\n', '\0'])
            {
                return Err(AutomationError::InvalidOption(
                    "invalid HTTP header name or value".into(),
                ));
            }
        }
        if let Some(state) = &self.storage_state {
            state.validate()?;
        }
        protocol_permissions(&self.permissions)?;
        Ok(())
    }
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StorageState {
    #[serde(default)]
    pub cookies: Vec<Value>,
    #[serde(default)]
    pub origins: Vec<OriginStorage>,
}

impl std::fmt::Debug for StorageState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageState")
            .field("cookie_count", &self.cookies.len())
            .field("origin_count", &self.origins.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct OriginStorage {
    pub origin: String,
    #[serde(rename = "localStorage", default)]
    pub local_storage: Vec<StorageEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StorageEntry {
    pub name: String,
    pub value: String,
}

impl StorageState {
    pub fn validate(&self) -> Result<()> {
        for cookie in &self.cookies {
            if !cookie.is_object()
                || !cookie.get("name").is_some_and(Value::is_string)
                || !cookie.get("value").is_some_and(Value::is_string)
            {
                return Err(AutomationError::InvalidOption(
                    "each cookie requires string name and value".into(),
                ));
            }
        }
        let mut seen = std::collections::HashSet::new();
        for origin in &self.origins {
            let parsed = url::Url::parse(&origin.origin)
                .map_err(|_| AutomationError::InvalidOption("invalid storage origin".into()))?;
            if !matches!(parsed.scheme(), "http" | "https")
                || parsed.origin().ascii_serialization() != origin.origin
            {
                return Err(AutomationError::InvalidOption(
                    "storage origin must be an exact HTTP(S) origin without a path or credentials"
                        .into(),
                ));
            }
            if !seen.insert(&origin.origin) {
                return Err(AutomationError::InvalidOption(
                    "duplicate storage origin".into(),
                ));
            }
        }
        Ok(())
    }

    pub async fn read(path: impl AsRef<Path>) -> Result<Self> {
        let state: Self = serde_json::from_slice(&tokio::fs::read(path).await?)?;
        state.validate()?;
        Ok(state)
    }

    /// Write sensitive session state atomically, with owner-only Unix modes.
    /// No existing file is truncated unless a complete replacement is ready.
    pub async fn write(&self, path: impl AsRef<Path>) -> Result<()> {
        self.validate()?;
        let path = path.as_ref().to_path_buf();
        let contents = serde_json::to_vec_pretty(self)?;
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            if path
                .symlink_metadata()
                .is_ok_and(|meta| meta.file_type().is_symlink())
            {
                return Err(std::io::Error::other(
                    "refusing to replace a storage-state symlink",
                ));
            }
            let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
            use std::io::Write;
            temporary.write_all(&contents)?;
            temporary.as_file().sync_all()?;
            temporary.persist(&path).map_err(|error| error.error)?;
            Ok(())
        })
        .await
        .map_err(|error| AutomationError::InvalidResponse(error.to_string()))??;
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct Browser {
    client: CdpClient,
}

impl Browser {
    pub async fn connect(endpoint: &str) -> Result<Self> {
        Self::connect_with_options(endpoint, CdpOptions::default()).await
    }

    pub async fn connect_with_options(endpoint: &str, options: CdpOptions) -> Result<Self> {
        let client = CdpClient::connect(endpoint, options).await?;
        client
            .execute("Browser.getVersion", json!({}), None)
            .await?;
        Ok(Self { client })
    }

    pub fn from_client(client: CdpClient) -> Self {
        Self { client }
    }
    pub fn client(&self) -> &CdpClient {
        &self.client
    }

    pub async fn version(&self) -> Result<Value> {
        Ok(self
            .client
            .execute("Browser.getVersion", json!({}), None)
            .await?)
    }

    pub async fn new_context(&self, options: ContextOptions) -> Result<Context> {
        options.validate()?;
        let mut params = json!({"disposeOnDetach": true});
        if let Some(server) = &options.proxy_server {
            params["proxyServer"] = json!(server);
        }
        if let Some(bypass) = &options.proxy_bypass_list {
            params["proxyBypassList"] = json!(bypass);
        }
        let response = self
            .client
            .execute("Target.createBrowserContext", params, None)
            .await?;
        let id = string_field(&response, "browserContextId")?;
        let context = Context::new(self.client.clone(), Some(id), options);
        if let Err(error) = context.initialize().await {
            let _ = context.close().await;
            return Err(error);
        }
        Ok(context)
    }

    /// Use the browser's default persistent profile. Proxy routing for this
    /// profile must be configured when the engine process is launched.
    pub async fn default_context(&self, options: ContextOptions) -> Result<Context> {
        options.validate()?;
        if options.proxy_server.is_some() || options.proxy_bypass_list.is_some() {
            return Err(AutomationError::InvalidOption(
                "default-context proxy must be configured at process launch".into(),
            ));
        }
        let context = Context::new(self.client.clone(), None, options);
        context.initialize().await?;
        Ok(context)
    }

    pub async fn targets(&self) -> Result<Vec<Value>> {
        let result = self
            .client
            .execute("Target.getTargets", json!({}), None)
            .await?;
        result
            .get("targetInfos")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| AutomationError::InvalidResponse("targetInfos missing".into()))
    }

    /// Close the attached browser process, not merely this connection.
    pub async fn close(&self) -> Result<()> {
        let result = self.client.execute("Browser.close", json!({}), None).await;
        self.client.close();
        match result {
            Ok(_) | Err(CdpError::Closed) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn disconnect(&self) {
        self.client.close();
    }
}

struct ContextInner {
    client: CdpClient,
    id: Option<String>,
    options: ContextOptions,
    closed: AtomicBool,
    closing: AtomicBool,
    close_lock: tokio::sync::Mutex<()>,
    pages: Mutex<HashMap<String, Weak<PageInner>>>,
    storage: Mutex<BTreeMap<String, OriginStorage>>,
}

impl Drop for ContextInner {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel)
            && let (Some(id), Ok(runtime)) =
                (self.id.clone(), tokio::runtime::Handle::try_current())
        {
            let client = self.client.clone();
            runtime.spawn(async move {
                let _ = client
                    .execute(
                        "Target.disposeBrowserContext",
                        json!({"browserContextId": id}),
                        None,
                    )
                    .await;
            });
        }
    }
}

#[derive(Clone)]
pub struct Context {
    inner: Arc<ContextInner>,
}

impl std::fmt::Debug for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Context")
            .field("id", &self.inner.id)
            .field("closed", &self.inner.closed.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl Context {
    fn new(client: CdpClient, id: Option<String>, options: ContextOptions) -> Self {
        let storage = options
            .storage_state
            .as_ref()
            .map(|state| {
                state
                    .origins
                    .iter()
                    .cloned()
                    .map(|origin| (origin.origin.clone(), origin))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            inner: Arc::new(ContextInner {
                client,
                id,
                options,
                closed: AtomicBool::new(false),
                closing: AtomicBool::new(false),
                close_lock: tokio::sync::Mutex::new(()),
                pages: Mutex::new(HashMap::new()),
                storage: Mutex::new(storage),
            }),
        }
    }

    pub fn id(&self) -> Option<&str> {
        self.inner.id.as_deref()
    }
    pub fn client(&self) -> &CdpClient {
        &self.inner.client
    }

    fn ensure_open(&self) -> Result<()> {
        if self.inner.closed.load(Ordering::Acquire)
            || self.inner.closing.load(Ordering::Acquire)
            || self.inner.client.is_closed()
        {
            Err(AutomationError::Closed)
        } else {
            Ok(())
        }
    }

    async fn initialize(&self) -> Result<()> {
        if !self.inner.options.permissions.is_empty() {
            self.grant_permissions(&self.inner.options.permissions, None)
                .await?;
        }
        if let Some(state) = &self.inner.options.storage_state {
            self.restore_storage_state(state).await?;
        }
        Ok(())
    }

    fn context_params(&self, mut params: Value) -> Value {
        if let Some(id) = &self.inner.id {
            params["browserContextId"] = json!(id);
        }
        params
    }

    pub async fn new_page(&self) -> Result<Page> {
        self.create_page(false).await
    }

    async fn create_page(&self, storage_helper: bool) -> Result<Page> {
        self.ensure_open()?;
        let created = self
            .inner
            .client
            .execute(
                "Target.createTarget",
                self.context_params(json!({"url": "about:blank", "background": true})),
                None,
            )
            .await?;
        let target_id = string_field(&created, "targetId")?;
        let result = self.attach_page(&target_id, storage_helper).await;
        if result.is_err() {
            let _ = self
                .inner
                .client
                .execute("Target.closeTarget", json!({"targetId": target_id}), None)
                .await;
        }
        result
    }

    async fn attach_page(&self, target_id: &str, storage_helper: bool) -> Result<Page> {
        let attached = self
            .inner
            .client
            .execute(
                "Target.attachToTarget",
                json!({"targetId": target_id, "flatten": true}),
                None,
            )
            .await?;
        let session_id = string_field(&attached, "sessionId")?;
        let page = Page {
            inner: Arc::new(PageInner {
                context: self.clone(),
                target_id: target_id.to_owned(),
                session_id,
                closed: AtomicBool::new(false),
                closing: AtomicBool::new(false),
                close_lock: tokio::sync::Mutex::new(()),
                tasks: Mutex::new(Vec::new()),
                event_failure: Mutex::new(None),
                input_state: Arc::new(tokio::sync::Mutex::new(crate::input::InputState::default())),
                storage_helper,
            }),
        };
        self.inner
            .pages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(target_id.to_owned(), Arc::downgrade(&page.inner));
        page.initialize().await?;
        Ok(page)
    }

    pub fn pages(&self) -> Vec<Page> {
        let mut pages = self.inner.pages.lock().unwrap_or_else(|e| e.into_inner());
        pages.retain(|_, page| page.strong_count() > 0);
        pages
            .values()
            .filter_map(Weak::upgrade)
            .filter(|page| !page.closed.load(Ordering::Acquire))
            .map(|inner| Page { inner })
            .collect()
    }

    pub async fn grant_permissions(
        &self,
        permissions: &[String],
        origin: Option<&str>,
    ) -> Result<()> {
        self.ensure_open()?;
        let permissions = protocol_permissions(permissions)?;
        let mut params = self.context_params(json!({"permissions": permissions}));
        if let Some(origin) = origin.filter(|value| *value != "*") {
            params["origin"] = json!(origin);
        }
        self.inner
            .client
            .execute("Browser.grantPermissions", params, None)
            .await?;
        Ok(())
    }

    pub async fn clear_permissions(&self) -> Result<()> {
        self.ensure_open()?;
        self.inner
            .client
            .execute(
                "Browser.resetPermissions",
                self.context_params(json!({})),
                None,
            )
            .await?;
        Ok(())
    }

    pub async fn cookies(&self) -> Result<Vec<Value>> {
        self.ensure_open()?;
        let result = self
            .inner
            .client
            .execute("Storage.getCookies", self.context_params(json!({})), None)
            .await?;
        result
            .get("cookies")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| AutomationError::InvalidResponse("cookies missing".into()))
    }

    pub async fn add_cookies(&self, cookies: &[Value]) -> Result<()> {
        self.ensure_open()?;
        if cookies.is_empty() {
            return Ok(());
        }
        // Network.Cookie contains reporting-only fields; preserve all supported
        // CookieParam attributes (including partition keys) on round trips.
        let params: Vec<Value> = cookies
            .iter()
            .map(cookie_parameters)
            .collect::<Result<_>>()?;
        self.inner
            .client
            .execute(
                "Storage.setCookies",
                self.context_params(json!({"cookies": params})),
                None,
            )
            .await?;
        Ok(())
    }

    pub async fn clear_cookies(&self) -> Result<()> {
        self.ensure_open()?;
        self.inner
            .client
            .execute("Storage.clearCookies", self.context_params(json!({})), None)
            .await?;
        Ok(())
    }

    /// Export cookies and localStorage for origins visited by controlled pages.
    /// Temporary intercepted origin pages read the live storage partition, so
    /// this also captures changes made after leaving an earlier origin.
    /// IndexedDB, cache, history and service workers require a persistent profile.
    pub async fn storage_state(&self) -> Result<StorageState> {
        self.ensure_open()?;
        for page in self.pages() {
            page.capture_storage().await?;
        }
        let cookies = self.cookies().await?;
        let known_origins: Vec<String> = self
            .inner
            .storage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        let mut origins = Vec::with_capacity(known_origins.len());
        for origin in known_origins {
            origins.push(self.visit_storage_origin(&origin, None).await?);
        }
        Ok(StorageState { cookies, origins })
    }

    pub async fn restore_storage_state(&self, state: &StorageState) -> Result<()> {
        self.ensure_open()?;
        state.validate()?;
        self.add_cookies(&state.cookies).await?;
        for origin in &state.origins {
            self.visit_storage_origin(&origin.origin, Some(origin))
                .await?;
            self.inner
                .storage
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(origin.origin.clone(), origin.clone());
        }
        Ok(())
    }

    /// Populate/read an origin through the browser's real storage implementation
    /// without contacting that origin's server or running its application code.
    /// The interception is scoped to a temporary target in this context.
    async fn visit_storage_origin(
        &self,
        origin: &str,
        restore: Option<&OriginStorage>,
    ) -> Result<OriginStorage> {
        let page = self.create_page(true).await?;
        let mut events = self.client().subscribe();
        page.execute(
            "Fetch.enable",
            json!({"patterns": [{"urlPattern": "*", "requestStage": "Request"}]}),
        )
        .await?;
        let client = self.client().clone();
        let session = page.session_id().to_owned();
        let task = tokio::spawn(async move {
            loop {
                let event = events.recv().await?;
                if event.session_id.as_deref() == Some(&session)
                    && event.method == "Fetch.requestPaused"
                {
                    let request_id = event
                        .params
                        .get("requestId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            CdpError::InvalidResponse("intercepted request missing ID".into())
                        })?;
                    client.execute("Fetch.fulfillRequest", json!({
                        "requestId": request_id, "responseCode": 200,
                        "responseHeaders": [{"name": "Content-Type", "value": "text/html; charset=utf-8"}],
                        "body": STANDARD.encode("<!doctype html><meta charset=utf-8><title>Session storage</title>")
                    }), Some(&session)).await?;
                }
            }
            #[allow(unreachable_code)]
            Ok::<(), CdpError>(())
        });
        let _guard = TaskGuard(task.abort_handle());
        let operation = async {
            page.goto_with_options(&format!("{origin}/"), NavigationOptions::default()).await?;
            if let Some(state) = restore {
                let entries = serde_json::to_string(&state.local_storage)?;
                page.evaluate_isolated(&format!("(() => {{ for (const entry of {entries}) localStorage.setItem(entry.name, entry.value); return true; }})()")).await?;
            }
            let value = page.evaluate_isolated("({origin: location.origin, localStorage: Object.keys(localStorage).sort().map(name => ({name, value: localStorage.getItem(name)}))})").await?;
            Ok::<OriginStorage, AutomationError>(serde_json::from_value(value)?)
        }.await;
        let cleanup = page.close().await;
        match operation {
            Ok(state) => {
                cleanup?;
                Ok(state)
            }
            Err(error) => Err(error),
        }
    }

    /// Enable downloads into an explicit directory. This affects the selected
    /// context only and exposes progress events through `client().subscribe()`.
    pub async fn set_download_directory(&self, path: impl AsRef<Path>) -> Result<()> {
        self.ensure_open()?;
        let path = path
            .as_ref()
            .to_str()
            .ok_or_else(|| AutomationError::InvalidOption("download path is not UTF-8".into()))?;
        self.inner
            .client
            .execute(
                "Browser.setDownloadBehavior",
                self.context_params(
                    json!({"behavior": "allow", "downloadPath": path, "eventsEnabled": true}),
                ),
                None,
            )
            .await?;
        Ok(())
    }

    pub async fn close(&self) -> Result<()> {
        let _exclusive_close = self.inner.close_lock.lock().await;
        if self.inner.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        // Cancellation releases both guards. The next close retries disposal;
        // only an acknowledged operation changes the durable closed state.
        let _closing = ClosingGuard::new(&self.inner.closing);
        if let Some(id) = &self.inner.id {
            if let Err(error) = self
                .inner
                .client
                .execute(
                    "Target.disposeBrowserContext",
                    json!({"browserContextId": id}),
                    None,
                )
                .await
            {
                return Err(error.into());
            }
            for page in self.pages() {
                page.inner.closed.store(true, Ordering::Release);
                for task in page
                    .inner
                    .tasks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .drain(..)
                {
                    task.abort();
                }
            }
        } else {
            for page in self.pages() {
                page.close().await?;
            }
        }
        self.inner.closed.store(true, Ordering::Release);
        Ok(())
    }
}

struct PageInner {
    context: Context,
    target_id: String,
    session_id: String,
    closed: AtomicBool,
    closing: AtomicBool,
    close_lock: tokio::sync::Mutex<()>,
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    event_failure: Mutex<Option<CdpError>>,
    input_state: Arc<tokio::sync::Mutex<crate::input::InputState>>,
    storage_helper: bool,
}

struct TaskGuard(tokio::task::AbortHandle);
impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct ClosingGuard<'a>(&'a AtomicBool);

impl<'a> ClosingGuard<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag)
    }
}

impl Drop for ClosingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Drop for PageInner {
    fn drop(&mut self) {
        for task in self
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            task.abort();
        }
        if !self.closed.swap(true, Ordering::AcqRel)
            && !self.context.inner.closed.load(Ordering::Acquire)
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let client = self.context.inner.client.clone();
            let id = self.target_id.clone();
            runtime.spawn(async move {
                let _ = client
                    .execute("Target.closeTarget", json!({"targetId": id}), None)
                    .await;
            });
        }
    }
}

#[derive(Clone)]
pub struct Page {
    inner: Arc<PageInner>,
}

impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Page")
            .field("target_id", &self.inner.target_id)
            .field("closed", &self.inner.closed.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WaitUntil {
    Commit,
    DomContentLoaded,
    #[default]
    Load,
}

#[derive(Debug, Clone)]
pub struct NavigationOptions {
    pub wait_until: WaitUntil,
    pub timeout: Duration,
}
impl Default for NavigationOptions {
    fn default() -> Self {
        Self {
            wait_until: WaitUntil::Load,
            timeout: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScreenshotOptions {
    pub format: String,
    pub quality: Option<u8>,
    pub full_page: bool,
}
impl Default for ScreenshotOptions {
    fn default() -> Self {
        Self {
            format: "png".into(),
            quality: None,
            full_page: false,
        }
    }
}

impl Page {
    pub fn target_id(&self) -> &str {
        &self.inner.target_id
    }
    pub fn session_id(&self) -> &str {
        &self.inner.session_id
    }
    pub fn context(&self) -> &Context {
        &self.inner.context
    }
    pub fn client(&self) -> &CdpClient {
        &self.inner.context.inner.client
    }
    pub(crate) fn input_state(&self) -> Arc<tokio::sync::Mutex<crate::input::InputState>> {
        self.inner.input_state.clone()
    }

    fn ensure_open(&self) -> Result<()> {
        self.inner.context.ensure_open()?;
        if let Some(error) = self
            .inner
            .event_failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Err(error.into());
        }
        if self.inner.closed.load(Ordering::Acquire) || self.inner.closing.load(Ordering::Acquire) {
            Err(AutomationError::Closed)
        } else {
            Ok(())
        }
    }

    pub async fn execute(&self, method: &str, params: Value) -> Result<Value> {
        self.ensure_open()?;
        Ok(self
            .client()
            .execute(method, params, Some(&self.inner.session_id))
            .await?)
    }

    async fn initialize(&self) -> Result<()> {
        let mut events = self.client().subscribe();
        let weak = Arc::downgrade(&self.inner);
        let origin_task = tokio::spawn(async move {
            loop {
                let event = match events.recv().await {
                    Ok(event) => event,
                    Err(error) => {
                        if let Some(page) = weak.upgrade() {
                            *page.event_failure.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(error);
                        }
                        break;
                    }
                };
                let Some(page) = weak.upgrade() else {
                    break;
                };
                if event.session_id.as_deref() == Some(&page.session_id)
                    && event.method == "Page.frameNavigated"
                    && let Some(url) = event
                        .params
                        .pointer("/frame/url")
                        .and_then(Value::as_str)
                        .and_then(|url| url::Url::parse(url).ok())
                    && matches!(url.scheme(), "http" | "https")
                {
                    let origin = url.origin().ascii_serialization();
                    page.context
                        .inner
                        .storage
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .entry(origin.clone())
                        .or_insert(OriginStorage {
                            origin,
                            local_storage: Vec::new(),
                        });
                }
            }
        });
        self.inner
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(origin_task.abort_handle());
        self.execute("Page.enable", json!({})).await?;
        self.execute("Runtime.enable", json!({})).await?;
        self.execute("Network.enable", json!({})).await?;
        self.execute("Page.setLifecycleEventsEnabled", json!({"enabled": true}))
            .await?;
        if self.inner.storage_helper {
            self.execute("Network.setBypassServiceWorker", json!({"bypass": true}))
                .await?;
            return Ok(());
        }
        let options = &self.inner.context.inner.options;
        if let Some(viewport) = &options.viewport {
            self.set_viewport(viewport).await?;
        } else if options.device_scale_factor.is_some() || options.is_mobile {
            let metrics = self.execute("Page.getLayoutMetrics", json!({})).await?;
            let bounds = metrics
                .get("cssLayoutViewport")
                .or_else(|| metrics.get("layoutViewport"))
                .ok_or_else(|| {
                    AutomationError::InvalidResponse("native viewport metrics missing".into())
                })?;
            let dimension = |name: &str| -> Result<u32> {
                let value = bounds.get(name).and_then(Value::as_f64).ok_or_else(|| {
                    AutomationError::InvalidResponse("native viewport dimension missing".into())
                })?;
                if !value.is_finite() || value <= 0.0 || value > f64::from(u32::MAX) {
                    return Err(AutomationError::InvalidResponse(
                        "native viewport dimension invalid".into(),
                    ));
                }
                Ok(value.round() as u32)
            };
            self.set_viewport(&Viewport {
                width: dimension("clientWidth")?,
                height: dimension("clientHeight")?,
                device_scale_factor: options.device_scale_factor.unwrap_or(1.0),
                mobile: options.is_mobile,
            })
            .await?;
        }
        if let Some(user_agent) = &options.user_agent {
            self.execute(
                "Network.setUserAgentOverride",
                json!({"userAgent": user_agent}),
            )
            .await?;
        }
        if let Some(timezone) = &options.timezone {
            self.set_timezone(timezone).await?;
        }
        if let Some(locale) = &options.locale {
            self.set_locale(locale).await?;
        }
        let mut media = Vec::new();
        if let Some(scheme) = &options.color_scheme {
            media.push(json!({"name": "prefers-color-scheme", "value": scheme}));
        }
        if let Some(motion) = &options.reduced_motion {
            media.push(json!({"name": "prefers-reduced-motion", "value": motion}));
        }
        if let Some(colors) = &options.forced_colors {
            media.push(json!({"name": "forced-colors", "value": colors}));
        }
        if !media.is_empty() {
            self.execute("Emulation.setEmulatedMedia", json!({"features": media}))
                .await?;
        }
        if options.offline {
            self.set_offline(true).await?;
        }
        if let Some(enabled) = options.java_script_enabled {
            self.execute(
                "Emulation.setScriptExecutionDisabled",
                json!({"value": !enabled}),
            )
            .await?;
        }
        if options.ignore_https_errors {
            self.execute(
                "Security.setIgnoreCertificateErrors",
                json!({"ignore": true}),
            )
            .await?;
        }
        if let Some(enabled) = options.has_touch {
            self.execute(
                "Emulation.setTouchEmulationEnabled",
                json!({"enabled": enabled, "maxTouchPoints": 1}),
            )
            .await?;
        }
        if options.bypass_csp {
            self.execute("Page.setBypassCSP", json!({"enabled": true}))
                .await?;
        }
        if options.bypass_service_workers {
            self.execute("Network.setBypassServiceWorker", json!({"bypass": true}))
                .await?;
        }
        if let Some(geo) = &options.geolocation {
            self.execute("Emulation.setGeolocationOverride", json!({"latitude": geo.latitude, "longitude": geo.longitude, "accuracy": geo.accuracy})).await?;
        }
        if !options.extra_http_headers.is_empty() {
            self.set_extra_http_headers(&options.extra_http_headers)
                .await?;
        }
        Ok(())
    }

    pub async fn goto(&self, url: &str) -> Result<Value> {
        self.goto_with_options(url, NavigationOptions::default())
            .await
    }

    pub async fn goto_with_options(&self, url: &str, options: NavigationOptions) -> Result<Value> {
        self.ensure_open()?;
        let resolved = match url::Url::parse(url) {
            Ok(url) => url,
            Err(_) => {
                let base = self
                    .inner
                    .context
                    .inner
                    .options
                    .base_url
                    .as_ref()
                    .ok_or_else(|| {
                        AutomationError::InvalidOption(
                            "relative navigation requires base_url".into(),
                        )
                    })?;
                url::Url::parse(base)
                    .and_then(|base| base.join(url))
                    .map_err(|_| AutomationError::InvalidOption("invalid navigation URL".into()))?
            }
        };
        self.capture_storage().await?;
        let mut events = self.client().subscribe();
        let response = self
            .execute("Page.navigate", json!({"url": resolved.as_str()}))
            .await?;
        if let Some(error) = response
            .get("errorText")
            .and_then(Value::as_str)
            .filter(|error| !error.is_empty())
        {
            return Err(AutomationError::Navigation(error.to_owned()));
        }
        if options.wait_until == WaitUntil::Commit
            || response.get("loaderId").is_none()
            || response.get("isDownload") == Some(&Value::Bool(true))
        {
            return Ok(response);
        }
        let loader = string_field(&response, "loaderId")?;
        let frame = string_field(&response, "frameId")?;
        let name = match options.wait_until {
            WaitUntil::DomContentLoaded => "DOMContentLoaded",
            _ => "load",
        };
        let wait = tokio::time::timeout(options.timeout, async {
            loop {
                let event = events.recv().await?;
                if event.session_id.as_deref() == Some(self.session_id())
                    && event.method == "Page.lifecycleEvent"
                    && event.params.get("loaderId").and_then(Value::as_str) == Some(&loader)
                    && event.params.get("frameId").and_then(Value::as_str) == Some(&frame)
                    && event.params.get("name").and_then(Value::as_str) == Some(name)
                {
                    return Ok::<(), CdpError>(());
                }
            }
        })
        .await;
        match wait {
            Ok(Ok(())) => Ok(response),
            Ok(Err(error)) => Err(error.into()),
            Err(_) => {
                let _ = self.execute("Page.stopLoading", json!({})).await;
                Err(CdpError::Timeout {
                    method: format!("navigation:{name}"),
                    timeout_ms: u64::try_from(options.timeout.as_millis()).unwrap_or(u64::MAX),
                }
                .into())
            }
        }
    }

    pub async fn evaluate(&self, expression: &str) -> Result<Value> {
        let response = self.execute("Runtime.evaluate", json!({"expression": expression, "awaitPromise": true, "returnByValue": true, "userGesture": true})).await?;
        evaluation_value(response)
    }

    /// Run automation helpers in a separate realm; no page-global API patches.
    pub async fn evaluate_isolated(&self, expression: &str) -> Result<Value> {
        let tree = self.execute("Page.getFrameTree", json!({})).await?;
        let frame = tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .ok_or_else(|| AutomationError::InvalidResponse("main frame missing".into()))?;
        let world = self
            .execute(
                "Page.createIsolatedWorld",
                json!({"frameId": frame, "worldName": "noxviola-automation"}),
            )
            .await?;
        let id = world
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or_else(|| AutomationError::InvalidResponse("isolated context missing".into()))?;
        let response = self.execute("Runtime.evaluate", json!({"expression": expression, "contextId": id, "awaitPromise": true, "returnByValue": true, "userGesture": true})).await?;
        evaluation_value(response)
    }

    pub async fn title(&self) -> Result<String> {
        self.evaluate_isolated("document.title")
            .await?
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| AutomationError::InvalidResponse("title is not a string".into()))
    }

    pub async fn content(&self) -> Result<String> {
        self.evaluate_isolated("document.documentElement.outerHTML")
            .await?
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| AutomationError::InvalidResponse("HTML is not a string".into()))
    }

    pub async fn set_content(&self, html: &str) -> Result<()> {
        let tree = self.execute("Page.getFrameTree", json!({})).await?;
        let frame = tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .ok_or_else(|| AutomationError::InvalidResponse("main frame missing".into()))?;
        self.execute(
            "Page.setDocumentContent",
            json!({"frameId": frame, "html": html}),
        )
        .await?;
        Ok(())
    }

    pub async fn screenshot(&self, options: ScreenshotOptions) -> Result<Vec<u8>> {
        if !matches!(options.format.as_str(), "png" | "jpeg" | "webp")
            || options.quality.is_some_and(|q| q > 100)
        {
            return Err(AutomationError::InvalidOption(
                "invalid screenshot format or quality".into(),
            ));
        }
        let mut params = json!({"format": options.format, "fromSurface": true, "captureBeyondViewport": options.full_page});
        if let Some(quality) = options.quality {
            params["quality"] = json!(quality);
        }
        if options.full_page {
            let layout = self.execute("Page.getLayoutMetrics", json!({})).await?;
            let bounds = layout
                .get("cssContentSize")
                .or_else(|| layout.get("contentSize"))
                .ok_or_else(|| AutomationError::InvalidResponse("content bounds missing".into()))?;
            params["clip"] = json!({"x": 0, "y": 0, "width": bounds["width"], "height": bounds["height"], "scale": 1});
        }
        binary_result(self.execute("Page.captureScreenshot", params).await?)
    }

    pub async fn pdf(&self, mut options: Value) -> Result<Vec<u8>> {
        if !options.is_object() {
            return Err(AutomationError::InvalidOption(
                "PDF options must be an object".into(),
            ));
        }
        options["transferMode"] = json!("ReturnAsBase64");
        binary_result(self.execute("Page.printToPDF", options).await?)
    }

    pub async fn set_viewport(&self, viewport: &Viewport) -> Result<()> {
        ContextOptions {
            viewport: Some(viewport.clone()),
            ..ContextOptions::default()
        }
        .validate()?;
        self.execute("Emulation.setDeviceMetricsOverride", json!({"width": viewport.width, "height": viewport.height, "deviceScaleFactor": viewport.device_scale_factor, "mobile": viewport.mobile})).await?;
        Ok(())
    }

    pub async fn set_timezone(&self, timezone: &str) -> Result<()> {
        self.execute(
            "Emulation.setTimezoneOverride",
            json!({"timezoneId": timezone}),
        )
        .await?;
        Ok(())
    }

    pub async fn set_locale(&self, locale: &str) -> Result<()> {
        self.execute("Emulation.setLocaleOverride", json!({"locale": locale}))
            .await?;
        Ok(())
    }

    pub async fn set_extra_http_headers(&self, headers: &BTreeMap<String, String>) -> Result<()> {
        ContextOptions {
            extra_http_headers: headers.clone(),
            ..ContextOptions::default()
        }
        .validate()?;
        self.execute("Network.setExtraHTTPHeaders", json!({"headers": headers}))
            .await?;
        Ok(())
    }

    pub async fn set_offline(&self, offline: bool) -> Result<()> {
        self.execute("Network.emulateNetworkConditions", json!({"offline": offline, "latency": 0, "downloadThroughput": -1, "uploadThroughput": -1})).await?;
        Ok(())
    }

    pub async fn mouse_move(&self, x: f64, y: f64) -> Result<()> {
        finite_point(x, y)?;
        self.immediate_input(vec![crate::humanize::InputEvent::Move { x, y }])
            .await
    }

    pub async fn mouse_click(&self, x: f64, y: f64, button: &str, count: u8) -> Result<()> {
        finite_point(x, y)?;
        let button = match button {
            "left" => crate::humanize::MouseButton::Left,
            "right" => crate::humanize::MouseButton::Right,
            "middle" => crate::humanize::MouseButton::Middle,
            _ => {
                return Err(AutomationError::InvalidOption(
                    "button must be left, right, or middle".into(),
                ));
            }
        };
        if count == 0 {
            return Err(AutomationError::InvalidOption(
                "click count must be positive".into(),
            ));
        }
        self.immediate_input(vec![
            crate::humanize::InputEvent::Move { x, y },
            crate::humanize::InputEvent::MouseDown {
                button,
                click_count: count,
            },
            crate::humanize::InputEvent::MouseUp {
                button,
                click_count: count,
            },
        ])
        .await
    }

    pub async fn scroll(&self, x: f64, y: f64, delta_x: f64, delta_y: f64) -> Result<()> {
        finite_point(x, y)?;
        finite_point(delta_x, delta_y)?;
        self.immediate_input(vec![
            crate::humanize::InputEvent::Move { x, y },
            crate::humanize::InputEvent::Wheel { delta_x, delta_y },
        ])
        .await
    }

    pub async fn insert_text(&self, text: &str) -> Result<()> {
        self.immediate_input(vec![crate::humanize::InputEvent::InsertText {
            text: text.to_owned(),
        }])
        .await
    }

    /// Raw protocol escape hatch. Callers issuing partial key sequences own
    /// their balancing/serialization; prefer `press` or `run_input_plan`.
    pub async fn key_event(&self, event: Value) -> Result<()> {
        if !event.is_object() {
            return Err(AutomationError::InvalidOption(
                "key event must be an object".into(),
            ));
        }
        self.execute("Input.dispatchKeyEvent", event).await?;
        Ok(())
    }

    pub async fn press(&self, key: &str) -> Result<()> {
        let code = match key {
            "Enter" | "Tab" | "Escape" | "Backspace" | "Delete" | "ArrowLeft" | "ArrowUp"
            | "ArrowRight" | "ArrowDown" | "Home" | "End" => key,
            _ => {
                return Err(AutomationError::InvalidOption(
                    "use key_event for a physical key not in the named-key shortcut set".into(),
                ));
            }
        };
        self.immediate_input(vec![
            crate::humanize::InputEvent::KeyDown {
                key: key.to_owned(),
                code: code.to_owned(),
                text: None,
                modifiers: 0,
            },
            crate::humanize::InputEvent::KeyUp {
                key: key.to_owned(),
                code: code.to_owned(),
                modifiers: 0,
            },
        ])
        .await
    }

    async fn immediate_input(&self, events: Vec<crate::humanize::InputEvent>) -> Result<()> {
        let plan = crate::humanize::InputPlan {
            duration_ms: 0,
            events: events
                .into_iter()
                .map(|event| crate::humanize::TimedInput { at_ms: 0, event })
                .collect(),
        };
        self.run_input_plan(&plan)
            .await
            .map_err(|error| AutomationError::Input(error.to_string()))?;
        Ok(())
    }

    pub fn locator(&self, selector: impl Into<String>) -> Locator {
        Locator {
            page: self.clone(),
            selector: selector.into(),
        }
    }

    async fn capture_storage(&self) -> Result<()> {
        let value = self.evaluate_isolated("(() => { if (!/^https?:$/.test(location.protocol)) return null; return {origin: location.origin, localStorage: Object.keys(localStorage).sort().map(name => ({name, value: localStorage.getItem(name)}))}; })()").await?;
        if !value.is_null() {
            let storage: OriginStorage = serde_json::from_value(value)?;
            self.inner
                .context
                .inner
                .storage
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(storage.origin.clone(), storage);
        }
        Ok(())
    }

    pub async fn close(&self) -> Result<()> {
        let _exclusive_close = self.inner.close_lock.lock().await;
        if self.inner.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        let _closing = ClosingGuard::new(&self.inner.closing);
        if let Err(error) = self
            .client()
            .execute(
                "Target.closeTarget",
                json!({"targetId": self.target_id()}),
                None,
            )
            .await
        {
            return Err(error.into());
        }
        self.inner.closed.store(true, Ordering::Release);
        for task in self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            task.abort();
        }
        self.inner
            .context
            .inner
            .pages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(self.target_id());
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct Locator {
    page: Page,
    selector: String,
}

impl Locator {
    fn element_script(&self, body: &str) -> Result<String> {
        let selector = serde_json::to_string(&self.selector)?;
        Ok(format!(
            "(() => {{ const matches = document.querySelectorAll({selector}); if (matches.length !== 1) throw new Error('Expected exactly one element, found ' + matches.length); const element = matches[0]; {body} }})()"
        ))
    }

    pub async fn count(&self) -> Result<u64> {
        let expression = format!(
            "document.querySelectorAll({}).length",
            serde_json::to_string(&self.selector)?
        );
        self.page
            .evaluate_isolated(&expression)
            .await?
            .as_u64()
            .ok_or_else(|| AutomationError::InvalidResponse("locator count missing".into()))
    }

    pub async fn text_content(&self) -> Result<Option<String>> {
        let result = self
            .page
            .evaluate_isolated(&self.element_script("return element.textContent;")?)
            .await?;
        Ok(result.as_str().map(str::to_owned))
    }

    pub async fn attribute(&self, name: &str) -> Result<Option<String>> {
        let body = format!(
            "return element.getAttribute({});",
            serde_json::to_string(name)?
        );
        let result = self
            .page
            .evaluate_isolated(&self.element_script(&body)?)
            .await?;
        Ok(result.as_str().map(str::to_owned))
    }

    pub async fn click(&self) -> Result<()> {
        let point = self.page.evaluate_isolated(&self.element_script("element.scrollIntoView({block:'center',inline:'center',behavior:'instant'}); const r = element.getBoundingClientRect(); const style = getComputedStyle(element); if (r.width <= 0 || r.height <= 0 || style.visibility !== 'visible' || style.display === 'none' || element.disabled || element.getAttribute('aria-disabled') === 'true') throw new Error('Element is not actionable'); const x = r.x+r.width/2, y = r.y+r.height/2; const hit = document.elementFromPoint(x,y); if (!hit || !(element === hit || element.contains(hit))) throw new Error('Element is obscured'); return {x,y};")?).await?;
        let x = point
            .get("x")
            .and_then(Value::as_f64)
            .ok_or_else(|| AutomationError::InvalidResponse("locator X missing".into()))?;
        let y = point
            .get("y")
            .and_then(Value::as_f64)
            .ok_or_else(|| AutomationError::InvalidResponse("locator Y missing".into()))?;
        self.page.mouse_click(x, y, "left", 1).await
    }

    pub async fn fill(&self, value: &str) -> Result<()> {
        self.page.evaluate_isolated(&self.element_script("if (element.disabled || element.readOnly) throw new Error('Element is not editable'); element.focus(); if (element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement) { element.select(); } else if (element.isContentEditable) { const range=document.createRange(); range.selectNodeContents(element); const selection=getSelection(); selection.removeAllRanges(); selection.addRange(range); } else throw new Error('Element is not an editable text control'); return true;")?).await?;
        self.page.insert_text(value).await
    }

    pub async fn type_text(&self, text: &str) -> Result<()> {
        self.page.evaluate_isolated(&self.element_script("if (element.disabled || element.readOnly) throw new Error('Element is not editable'); element.focus(); return true;")?).await?;
        self.page.insert_text(text).await
    }

    pub async fn press(&self, key: &str) -> Result<()> {
        self.page
            .evaluate_isolated(&self.element_script("element.focus(); return true;")?)
            .await?;
        self.page.press(key).await
    }

    pub async fn select_option(&self, values: &[String]) -> Result<Vec<String>> {
        let body = format!(
            "if (!(element instanceof HTMLSelectElement) || element.disabled) throw new Error('Element is not an enabled select'); const wanted = {}; if (!element.multiple && wanted.length > 1) throw new Error('Select does not allow multiple values'); for (const value of wanted) if (![...element.options].some(o => o.value === value && !o.disabled)) throw new Error('Option is missing or disabled'); for (const option of element.options) option.selected = wanted.includes(option.value); element.dispatchEvent(new Event('input',{{bubbles:true}})); element.dispatchEvent(new Event('change',{{bubbles:true}})); return [...element.selectedOptions].map(o=>o.value);",
            serde_json::to_string(values)?
        );
        Ok(serde_json::from_value(
            self.page
                .evaluate_isolated(&self.element_script(&body)?)
                .await?,
        )?)
    }

    pub async fn set_checked(&self, checked: bool) -> Result<()> {
        let current = self.page.evaluate_isolated(&self.element_script("if (!(element instanceof HTMLInputElement) || !['checkbox','radio'].includes(element.type)) throw new Error('Element is not a checkbox/radio'); return element.checked;")?).await?;
        if current.as_bool() != Some(checked) {
            self.click().await?;
        }
        let after = self
            .page
            .evaluate_isolated(&self.element_script("return element.checked;")?)
            .await?;
        if after.as_bool() != Some(checked) {
            return Err(AutomationError::Evaluation(
                "checkbox did not reach requested state".into(),
            ));
        }
        Ok(())
    }

    /// Await a DOM change, without a timer-based polling loop. A timeout remains
    /// explicit; the observer disconnects on success, timeout, or navigation.
    pub async fn wait_for_attached(&self, timeout: Duration) -> Result<()> {
        let selector = serde_json::to_string(&self.selector)?;
        let millis = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        let expression = format!(
            "new Promise((resolve,reject) => {{ const selector={selector}; if (document.querySelector(selector)) {{ resolve(true); return; }} const observer=new MutationObserver(() => {{ if (document.querySelector(selector)) {{ observer.disconnect(); clearTimeout(timer); resolve(true); }} }}); observer.observe(document,{{childList:true,subtree:true,attributes:true}}); const timer=setTimeout(() => {{ observer.disconnect(); reject(new Error('Element wait timed out')); }},{millis}); }})"
        );
        self.page.evaluate_isolated(&expression).await?;
        Ok(())
    }
}

fn cookie_parameters(cookie: &Value) -> Result<Value> {
    let object = cookie
        .as_object()
        .ok_or_else(|| AutomationError::InvalidOption("cookie must be an object".into()))?;
    if !object.get("name").is_some_and(Value::is_string)
        || !object.get("value").is_some_and(Value::is_string)
    {
        return Err(AutomationError::InvalidOption(
            "cookie requires name and value".into(),
        ));
    }
    let allowed = [
        "name",
        "value",
        "url",
        "domain",
        "path",
        "secure",
        "httpOnly",
        "sameSite",
        "expires",
        "priority",
        "sameParty",
        "sourceScheme",
        "sourcePort",
        "partitionKey",
    ];
    let mut result = serde_json::Map::new();
    for name in allowed {
        if let Some(value) = object.get(name) {
            result.insert(name.into(), value.clone());
        }
    }
    if object.get("session").and_then(Value::as_bool) == Some(true)
        || result
            .get("expires")
            .and_then(Value::as_f64)
            .is_some_and(|expires| expires < 0.0)
    {
        result.remove("expires");
    }
    Ok(Value::Object(result))
}

fn protocol_permissions(permissions: &[String]) -> Result<Vec<String>> {
    let mut mapped = std::collections::BTreeSet::new();
    for permission in permissions {
        let names: &[&str] = match permission.as_str() {
            "camera" => &["videoCapture"],
            "microphone" => &["audioCapture"],
            "background-sync" => &["backgroundSync"],
            "ambient-light-sensor" | "accelerometer" | "gyroscope" | "magnetometer" => &["sensors"],
            "clipboard-read" => &["clipboardReadWrite"],
            "clipboard-write" => &["clipboardSanitizedWrite"],
            "payment-handler" => &["paymentHandler"],
            "midi-sysex" => &["midiSysex"],
            "storage-access" => &["storageAccess"],
            "local-fonts" => &["localFonts"],
            "local-network-access" => &["localNetworkAccess", "localNetwork", "loopbackNetwork"],
            "screen-wake-lock" => &["wakeLockScreen"],
            "idle-detection" => &["idleDetection"],
            "window-management" => &["windowManagement"],
            name if [
                "ar",
                "audioCapture",
                "automaticFullscreen",
                "backgroundFetch",
                "backgroundSync",
                "cameraPanTiltZoom",
                "capturedSurfaceControl",
                "clipboardReadWrite",
                "clipboardSanitizedWrite",
                "displayCapture",
                "durableStorage",
                "geolocation",
                "handTracking",
                "idleDetection",
                "keyboardLock",
                "localFonts",
                "localNetwork",
                "localNetworkAccess",
                "loopbackNetwork",
                "midi",
                "midiSysex",
                "nfc",
                "notifications",
                "paymentHandler",
                "periodicBackgroundSync",
                "pointerLock",
                "protectedMediaIdentifier",
                "sensors",
                "smartCard",
                "speakerSelection",
                "storageAccess",
                "videoCapture",
                "vr",
                "wakeLockScreen",
                "wakeLockSystem",
                "webAppInstallation",
                "webPrinting",
                "windowManagement",
            ]
            .contains(&name) =>
            {
                mapped.insert(name.to_owned());
                continue;
            }
            _ => {
                return Err(AutomationError::InvalidOption(
                    "unknown browser permission".into(),
                ));
            }
        };
        mapped.extend(names.iter().map(|name| (*name).to_owned()));
    }
    Ok(mapped.into_iter().collect())
}

fn string_field(value: &Value, name: &str) -> Result<String> {
    value
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| AutomationError::InvalidResponse(format!("{name} missing")))
}

fn evaluation_value(response: Value) -> Result<Value> {
    if let Some(details) = response.get("exceptionDetails") {
        let description = details
            .pointer("/exception/description")
            .and_then(Value::as_str)
            .or_else(|| details.get("text").and_then(Value::as_str))
            .unwrap_or("unspecified JavaScript exception");
        return Err(AutomationError::Evaluation(description.to_owned()));
    }
    let result = response
        .get("result")
        .ok_or_else(|| AutomationError::InvalidResponse("evaluation result missing".into()))?;
    if let Some(value) = result.get("value") {
        return Ok(value.clone());
    }
    if result.get("type").and_then(Value::as_str) == Some("undefined") {
        return Ok(Value::Null);
    }
    if let Some(value) = result.get("unserializableValue").and_then(Value::as_str) {
        return Err(AutomationError::Evaluation(format!(
            "value cannot be represented as JSON: {value}"
        )));
    }
    Err(AutomationError::InvalidResponse(
        "evaluation value is not serializable; return a JSON-compatible value".into(),
    ))
}

fn binary_result(result: Value) -> Result<Vec<u8>> {
    let encoded = result
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| AutomationError::InvalidResponse("binary result data missing".into()))?;
    STANDARD
        .decode(encoded)
        .map_err(|error| AutomationError::InvalidResponse(error.to_string()))
}

fn finite_point(x: f64, y: f64) -> Result<()> {
    if !x.is_finite() || !y.is_finite() {
        return Err(AutomationError::InvalidOption(
            "coordinates must be finite".into(),
        ));
    }
    Ok(())
}
