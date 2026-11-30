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
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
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
pub use crate::config::{HttpCredentials, HttpCredentialsSend};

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
    pub screen: Option<crate::config::Viewport>,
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
    pub contrast: Option<String>,
    pub http_credentials: Option<HttpCredentials>,
    pub bypass_csp: bool,
    pub bypass_service_workers: bool,
    /// Prevent new page registrations as well as bypassing installed workers.
    pub block_service_workers: bool,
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
        if let Some(screen) = &self.screen
            && (self.viewport.is_none() || screen.width == 0 || screen.height == 0)
        {
            return Err(AutomationError::InvalidOption(
                "screen requires an emulated viewport and positive dimensions".into(),
            ));
        }
        if self
            .contrast
            .as_deref()
            .is_some_and(|value| !matches!(value, "no-preference" | "more"))
        {
            return Err(AutomationError::InvalidOption(
                "contrast must be no-preference or more".into(),
            ));
        }
        if let Some(credentials) = &self.http_credentials {
            credentials
                .validate()
                .map_err(|error| AutomationError::InvalidOption(error.to_string()))?;
        }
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
    #[serde(
        rename = "indexedDB",
        default,
        deserialize_with = "present_databases",
        skip_serializing_if = "Option::is_none"
    )]
    pub indexed_db: Option<Vec<crate::storage::IndexedDbDatabase>>,
}

fn present_databases<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Vec<crate::storage::IndexedDbDatabase>>, D::Error> {
    Vec::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct StorageStateOptions {
    #[serde(alias = "indexedDB")]
    pub indexed_db: bool,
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
            if origin.indexed_db.is_some() {
                crate::storage::validate_origin_state(&serde_json::to_value(origin)?)
                    .map_err(|error| AutomationError::InvalidOption(error.to_string()))?;
            }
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
    owns_context: bool,
    storage_helpers: Option<Arc<StorageHelpers>>,
}

#[derive(Default)]
struct StorageHelpers {
    targets: Mutex<std::collections::HashSet<String>>,
    changed: tokio::sync::Notify,
    remote: Arc<RemoteTargetStates>,
}

impl StorageHelpers {
    fn mark(&self, target: &str) {
        self.targets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(target.to_owned());
        self.remote.set(target, RemoteTargetStatus::Internal);
        self.changed.notify_waiters();
    }
    fn contains(&self, target: &str) -> bool {
        self.targets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(target)
    }
    fn forget(&self, target: &str) {
        self.targets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(target);
    }
}

impl Drop for ContextInner {
    fn drop(&mut self) {
        if self.owns_context
            && !self.closed.swap(true, Ordering::AcqRel)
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
        Self::with_ownership(client, id, options, true, None)
    }

    fn with_ownership(
        client: CdpClient,
        id: Option<String>,
        options: ContextOptions,
        owns_context: bool,
        storage_helpers: Option<Arc<StorageHelpers>>,
    ) -> Self {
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
                owns_context,
                storage_helpers,
            }),
        }
    }

    pub fn id(&self) -> Option<&str> {
        self.inner.id.as_deref()
    }
    pub fn client(&self) -> &CdpClient {
        &self.inner.client
    }

    pub fn options(&self) -> &ContextOptions {
        &self.inner.options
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
                self.context_params(json!({"url": "about:blank", "background": storage_helper})),
                None,
            )
            .await?;
        let target_id = string_field(&created, "targetId")?;
        if storage_helper && let Some(helpers) = &self.inner.storage_helpers {
            helpers.mark(&target_id);
        }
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
        let page = self.page_from_session(target_id, session_id, storage_helper, true);
        page.initialize(true).await?;
        Ok(page)
    }

    fn page_from_session(
        &self,
        target_id: &str,
        session_id: String,
        storage_helper: bool,
        owns_target: bool,
    ) -> Page {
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
                owns_target,
            }),
        };
        self.inner
            .pages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(target_id.to_owned(), Arc::downgrade(&page.inner));
        page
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
    /// IndexedDB is opt-in through `storage_state_with_options`; cache, history
    /// and service-worker registrations remain persistent-profile data.
    pub async fn storage_state(&self) -> Result<StorageState> {
        self.storage_state_with_options(StorageStateOptions::default())
            .await
    }

    pub async fn storage_state_with_options(
        &self,
        options: StorageStateOptions,
    ) -> Result<StorageState> {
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
            origins.push(
                self.visit_storage_origin(&origin, None, options.indexed_db)
                    .await?,
            );
        }
        Ok(StorageState { cookies, origins })
    }

    pub async fn restore_storage_state(&self, state: &StorageState) -> Result<()> {
        self.ensure_open()?;
        state.validate()?;
        self.add_cookies(&state.cookies).await?;
        for origin in &state.origins {
            self.visit_storage_origin(&origin.origin, Some(origin), origin.indexed_db.is_some())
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
        include_indexed_db: bool,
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
                let expression = if state.indexed_db.is_some() {
                    crate::storage::restore_expression(&serde_json::to_value(state)?).map_err(|error| AutomationError::InvalidOption(error.to_string()))?
                } else {
                    let entries = serde_json::to_string(&state.local_storage)?;
                    format!("(() => {{ for (const entry of {entries}) localStorage.setItem(entry.name, entry.value); return true; }})()")
                };
                page.evaluate_isolated(&expression).await?;
            }
            let expression = if include_indexed_db { crate::storage::export_expression(true) }
                else { "({origin: location.origin, localStorage: Object.keys(localStorage).sort().map(name => ({name, value: localStorage.getItem(name)}))})".into() };
            let value = page.evaluate_isolated(&expression).await?;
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
    owns_target: bool,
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
            let session = self.session_id.clone();
            let owns_target = self.owns_target;
            runtime.spawn(async move {
                let _ = client
                    .execute(
                        if owns_target {
                            "Target.closeTarget"
                        } else {
                            "Target.detachFromTarget"
                        },
                        if owns_target {
                            json!({"targetId": id})
                        } else {
                            json!({"sessionId": session})
                        },
                        None,
                    )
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

/// Owns its attachment sessions, never external clients' targets or contexts.
/// Newly attached targets resume only after their configured defaults apply.
pub(crate) struct RemoteTargetDefaults {
    stop: tokio::sync::watch::Sender<bool>,
    failure: tokio::sync::watch::Receiver<Option<String>>,
    states: Arc<RemoteTargetStates>,
    client: CdpClient,
    deadline: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteTargetStatus {
    Pending,
    Ready,
    Internal,
    Gone,
}

#[derive(Default)]
struct RemoteTargetStates {
    entries: Mutex<HashMap<String, (String, tokio::sync::watch::Sender<RemoteTargetStatus>)>>,
}

impl RemoteTargetStates {
    fn subscribe(&self, target: &str) -> tokio::sync::watch::Receiver<RemoteTargetStatus> {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(target.to_owned())
            .or_insert_with(|| {
                (
                    String::new(),
                    tokio::sync::watch::channel(RemoteTargetStatus::Pending).0,
                )
            })
            .1
            .subscribe()
    }
    fn known(&self, target: &str) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains_key(target)
    }
    fn attach(&self, target: &str, context: &str) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let entry = entries.entry(target.to_owned()).or_insert_with(|| {
            (
                context.to_owned(),
                tokio::sync::watch::channel(RemoteTargetStatus::Pending).0,
            )
        });
        entry.0 = context.to_owned();
        if *entry.1.borrow() != RemoteTargetStatus::Internal {
            entry.1.send_replace(RemoteTargetStatus::Pending);
        }
    }
    fn set(&self, target: &str, status: RemoteTargetStatus) {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(target.to_owned())
            .or_insert_with(|| {
                (
                    String::new(),
                    tokio::sync::watch::channel(RemoteTargetStatus::Pending).0,
                )
            })
            .1
            .send_replace(status);
    }
    fn detached(&self, target: &str) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((_, state)) = entries.get(target)
            && *state.borrow() != RemoteTargetStatus::Internal
        {
            state.send_replace(RemoteTargetStatus::Gone);
            entries.remove(target);
        }
    }
    fn prune_context(&self, context: &str) {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|_, (key, _)| key != context);
    }
}

impl Drop for RemoteTargetDefaults {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

#[derive(Clone)]
struct RemoteContext {
    context: Context,
    ready: tokio::sync::watch::Receiver<Option<std::result::Result<(), String>>>,
}

enum RemoteInitialization {
    Context,
    PruneContext {
        key: String,
        exists: bool,
    },
    Target {
        session: String,
        page: Result<Option<Page>>,
    },
}

fn auto_attach_parameters(enabled: bool) -> Value {
    json!({"autoAttach": enabled, "waitForDebuggerOnStart": enabled, "flatten": true,
        "filter": [{"type": "page"}, {"type": "iframe"}, {"type": "worker"}, {"type": "service_worker"}, {"type": "shared_worker"}, {"exclude": true}]})
}

impl RemoteTargetDefaults {
    pub(crate) async fn start(
        browser: &Browser,
        initialized_default: &Context,
        accept_downloads: Option<bool>,
        download_directory: Option<std::path::PathBuf>,
        deadline: Duration,
    ) -> Result<Self> {
        let client = browser.client().clone();
        let options = initialized_default.options().clone();
        options.validate()?;
        let events = client.subscribe();
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let (failed, failure) = tokio::sync::watch::channel(None);
        let (fence, fenced) = tokio::sync::oneshot::channel();
        let states = Arc::new(RemoteTargetStates::default());
        let bridge = Self {
            stop,
            failure,
            states: states.clone(),
            client: client.clone(),
            deadline,
        };
        tokio::spawn(remote_target_loop(
            client.clone(),
            options,
            accept_downloads,
            download_directory,
            events,
            stopping,
            failed,
            fenced,
            states,
        ));
        let ready = async {
            client
                .execute("Target.setAutoAttach", auto_attach_parameters(true), None)
                .await?;
            // Ordered round trip drains existing-target notifications before the
            // actor decides that its initial work queue is empty.
            client
                .execute("Target.getTargetInfo", json!({}), None)
                .await?;
            let (ready, result) = tokio::sync::oneshot::channel();
            fence.send(ready).map_err(|_| AutomationError::Closed)?;
            result
                .await
                .map_err(|_| AutomationError::Closed)?
                .map_err(AutomationError::InvalidResponse)
        };
        let mut failed = bridge.failure();
        let initialized = async {
            tokio::select! {
                result = ready => result,
                error = async {
                    loop {
                        if let Some(error) = failed.borrow().clone() { break error; }
                        if failed.changed().await.is_err() { break "remote target observer stopped".into(); }
                    }
                } => Err(AutomationError::InvalidResponse(error)),
            }
        };
        tokio::time::timeout(deadline, initialized)
            .await
            .map_err(|_| {
                AutomationError::Navigation("remote target initialization timed out".into())
            })??;
        Ok(bridge)
    }

    pub(crate) fn failure(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.failure.clone()
    }

    pub(crate) async fn wait_target(&self, target: &str) -> Result<RemoteTargetStatus> {
        let mut failed = self.failure();
        let waiting = async {
            if !self.states.known(target) {
                match self
                    .client
                    .execute("Target.getTargetInfo", json!({"targetId": target}), None)
                    .await
                {
                    Ok(info) => {
                        let kind = info
                            .pointer("/targetInfo/type")
                            .and_then(Value::as_str)
                            .unwrap_or("other");
                        if !matches!(
                            kind,
                            "page" | "iframe" | "worker" | "service_worker" | "shared_worker"
                        ) {
                            return Ok(RemoteTargetStatus::Ready);
                        }
                    }
                    Err(error) => {
                        let error = AutomationError::Cdp(error);
                        if remote_target_disappeared(&error) {
                            return Ok(RemoteTargetStatus::Gone);
                        }
                        return Err(error);
                    }
                }
            }
            let mut status = self.states.subscribe(target);
            loop {
                let current = *status.borrow();
                if current != RemoteTargetStatus::Pending {
                    return Ok(current);
                }
                if let Some(error) = failed.borrow().clone() {
                    return Err(AutomationError::InvalidResponse(error));
                }
                tokio::select! {
                    result = status.changed() => { if result.is_err() && *status.borrow() == RemoteTargetStatus::Pending { return Err(AutomationError::Closed); } },
                    result = failed.changed() => { if result.is_err() { return Err(AutomationError::Closed); } },
                }
            }
        };
        tokio::time::timeout(self.deadline, waiting)
            .await
            .map_err(|_| {
                AutomationError::Navigation(
                    "remote target defaults were not ready before the configured deadline".into(),
                )
            })?
    }
}

#[allow(clippy::too_many_arguments)]
async fn remote_target_loop(
    client: CdpClient,
    options: ContextOptions,
    accept_downloads: Option<bool>,
    download_directory: Option<std::path::PathBuf>,
    mut events: crate::cdp::EventStream,
    mut stop: tokio::sync::watch::Receiver<bool>,
    failure: tokio::sync::watch::Sender<Option<String>>,
    mut fence: tokio::sync::oneshot::Receiver<
        tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
    >,
    states: Arc<RemoteTargetStates>,
) {
    let helpers = Arc::new(StorageHelpers {
        remote: states.clone(),
        ..Default::default()
    });
    let mut contexts = HashMap::<String, RemoteContext>::new();
    let mut targets = HashMap::<String, (String, String)>::new();
    let mut pages = HashMap::<String, Page>::new();
    let mut jobs = tokio::task::JoinSet::new();
    let mut fenced = false;
    let mut readiness: Option<tokio::sync::oneshot::Sender<std::result::Result<(), String>>> = None;
    let mut terminal_error = None;
    loop {
        if *stop.borrow() {
            break;
        }
        let immediate = if readiness.is_some() && jobs.is_empty() {
            match events.try_recv() {
                Ok(Some(event)) => Some(event),
                Ok(None) => {
                    if let Some(ready) = readiness.take() {
                        let _ = ready.send(Ok(()));
                    }
                    None
                }
                Err(error) => {
                    terminal_error = Some(error.to_string());
                    break;
                }
            }
        } else {
            None
        };
        let event = if let Some(event) = immediate {
            event
        } else {
            tokio::select! {
                _ = stop.changed() => break,
                result = &mut fence, if !fenced => { fenced = true; match result { Ok(ready) => readiness = Some(ready), Err(_) => break }; continue; },
                result = jobs.join_next(), if !jobs.is_empty() => {
                    match result {
                        Some(Ok(RemoteInitialization::Context)) => {},
                        Some(Ok(RemoteInitialization::PruneContext { key, exists })) => { if !exists && !targets.values().any(|(_, context)| context == &key) { contexts.remove(&key); states.prune_context(&key); } },
                        Some(Ok(RemoteInitialization::Target { session, page })) => {
                            if targets.contains_key(&session) {
                                match page {
                                    Ok(Some(page)) => { states.set(page.target_id(), RemoteTargetStatus::Ready); pages.insert(session, page); },
                                    Ok(None) => {},
                                    Err(error) if remote_target_disappeared(&error) => { if let Some((target, _)) = targets.remove(&session) { helpers.forget(&target); states.detached(&target); } },
                                    Err(error) => { terminal_error = Some(error.to_string()); break; }
                                }
                            }
                        },
                        Some(Err(_)) => { terminal_error = Some("remote target initializer stopped unexpectedly".into()); break; },
                        None => {}
                    }
                    continue;
                }
                event = events.recv() => match event { Ok(event) => event, Err(error) => { terminal_error = Some(error.to_string()); break; } }
            }
        };
        if event.method == "Target.detachedFromTarget" {
            if let Some(session) = event.params.get("sessionId").and_then(Value::as_str) {
                if let Some((target, context)) = targets.remove(session) {
                    helpers.forget(&target);
                    states.detached(&target);
                    if !targets.values().any(|(_, key)| key == &context) {
                        let client = client.clone();
                        jobs.spawn(async move {
                            let exists = client
                                .execute("Target.getBrowserContexts", json!({}), None)
                                .await
                                .ok()
                                .and_then(|value| {
                                    value
                                        .get("browserContextIds")
                                        .and_then(Value::as_array)
                                        .cloned()
                                })
                                .map(|ids| ids.iter().any(|id| id.as_str() == Some(&context)))
                                .unwrap_or(true);
                            RemoteInitialization::PruneContext {
                                key: context,
                                exists,
                            }
                        });
                    }
                }
                if let Some(page) = pages.remove(session) {
                    page.inner.closed.store(true, Ordering::Release);
                }
            }
            continue;
        }
        if event.method != "Target.attachedToTarget" {
            continue;
        }
        let Some(session) = event
            .params
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            terminal_error = Some("attached target omitted its session ID".into());
            break;
        };
        let Some(target) = event
            .params
            .pointer("/targetInfo/targetId")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            terminal_error = Some("attached target omitted its target ID".into());
            break;
        };
        let kind = event
            .params
            .pointer("/targetInfo/type")
            .and_then(Value::as_str)
            .unwrap_or("other")
            .to_owned();
        let context_id = event
            .params
            .pointer("/targetInfo/browserContextId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                event
                    .session_id
                    .as_ref()
                    .and_then(|parent| targets.get(parent))
                    .map(|(_, context)| context.clone())
                    .filter(|context| !context.is_empty())
            });
        let key = context_id.clone().unwrap_or_default();
        states.attach(&target, &key);
        let context = contexts
            .entry(key.clone())
            .or_insert_with(|| {
                let context = Context::with_ownership(
                    client.clone(),
                    context_id.clone(),
                    options.clone(),
                    false,
                    Some(helpers.clone()),
                );
                let (ready, readiness) = tokio::sync::watch::channel(None);
                let initialized = context.clone();
                let download_directory = download_directory.clone();
                jobs.spawn(async move {
                    let result = async {
                        let Some(id) = initialized.id() else {
                            return Ok::<(), AutomationError>(());
                        };
                        let existing = initialized
                            .client()
                            .execute("Target.getBrowserContexts", json!({}), None)
                            .await?;
                        let isolated = existing
                            .get("browserContextIds")
                            .and_then(Value::as_array)
                            .ok_or_else(|| {
                                AutomationError::InvalidResponse("browserContextIds missing".into())
                            })?
                            .iter()
                            .any(|value| value.as_str() == Some(id));
                        // Chromium may report an opaque default-context ID that is
                        // absent from its isolated-context list. Runtime restored it.
                        if !isolated {
                            return Ok(());
                        }
                        initialized.initialize().await?;
                        match accept_downloads {
                            Some(true) => {
                                initialized
                                    .set_download_directory(download_directory.ok_or_else(
                                        || {
                                            AutomationError::InvalidOption(
                                                "download directory is missing".into(),
                                            )
                                        },
                                    )?)
                                    .await?
                            }
                            Some(false) => {
                                initialized
                                    .client()
                                    .execute(
                                        "Browser.setDownloadBehavior",
                                        initialized.context_params(json!({"behavior": "deny"})),
                                        None,
                                    )
                                    .await?;
                            }
                            None => {}
                        }
                        Ok(())
                    }
                    .await
                    .map_err(|error| error.to_string());
                    ready.send_replace(Some(result));
                    RemoteInitialization::Context
                });
                RemoteContext {
                    context,
                    ready: readiness,
                }
            })
            .clone();
        targets.insert(session.clone(), (target.clone(), key));
        let helpers = helpers.clone();
        let client = client.clone();
        jobs.spawn(async move {
            let page =
                initialize_remote_target(&client, &target, &session, &kind, context, helpers).await;
            RemoteInitialization::Target { session, page }
        });
    }
    if let Some(error) = terminal_error {
        failure.send_replace(Some(error.clone()));
        if let Some(ready) = readiness.take() {
            let _ = ready.send(Err(error));
        }
    }
    jobs.abort_all();
    while jobs.join_next().await.is_some() {}
    // Teardown must not strand targets paused by this attachment.
    let mut resumes = tokio::task::JoinSet::new();
    for session in targets.keys() {
        let client = client.clone();
        let session = session.clone();
        resumes.spawn(async move {
            let _ = client
                .execute("Runtime.runIfWaitingForDebugger", json!({}), Some(&session))
                .await;
        });
    }
    while resumes.join_next().await.is_some() {}
    let _ = client
        .execute("Target.setAutoAttach", auto_attach_parameters(false), None)
        .await;
    drop(pages);
}

fn remote_target_disappeared(error: &AutomationError) -> bool {
    matches!(error, AutomationError::Cdp(CdpError::Protocol { message, .. }) if ["Target closed", "Session closed", "No session with given id", "No target with given id", "Not attached to an active page"].iter().any(|known| message.contains(known)))
}

async fn initialize_remote_target(
    client: &CdpClient,
    target: &str,
    session: &str,
    kind: &str,
    mut context: RemoteContext,
    helpers: Arc<StorageHelpers>,
) -> Result<Option<Page>> {
    loop {
        let changed = helpers.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if helpers.contains(target) {
            client
                .execute("Runtime.runIfWaitingForDebugger", json!({}), Some(session))
                .await?;
            return Ok(None);
        }
        if let Some(result) = context.ready.borrow().clone() {
            result.map_err(AutomationError::InvalidResponse)?;
            break;
        }
        tokio::select! { _ = &mut changed => {}, result = context.ready.changed() => result.map_err(|_| AutomationError::Closed)?, }
    }
    let page = context
        .context
        .page_from_session(target, session.to_owned(), false, false);
    match kind {
        "page" | "iframe" => page.initialize(kind == "page").await?,
        "worker" | "service_worker" | "shared_worker" => page.initialize_worker().await?,
        _ => {
            client
                .execute("Runtime.runIfWaitingForDebugger", json!({}), Some(session))
                .await?;
            return Ok(None);
        }
    }
    client
        .execute(
            "Target.setAutoAttach",
            auto_attach_parameters(true),
            Some(session),
        )
        .await?;
    client
        .execute("Runtime.runIfWaitingForDebugger", json!({}), Some(session))
        .await?;
    Ok(Some(page))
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

    async fn initialize(&self, main_frame: bool) -> Result<()> {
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
                            indexed_db: None,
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
        if main_frame {
            // Chromium's wheel dispatch awaits a visual-state acknowledgement.
            // Keep user pages compositor-active even after another tab opens,
            // matching the upstream automation target policy. Storage helper
            // pages and child iframe sessions must not take this ownership.
            self.execute(
                "Emulation.setFocusEmulationEnabled",
                json!({"enabled": true}),
            )
            .await?;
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
        if let Some(user_agent) = &options.user_agent
            && options.locale.is_none()
        {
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
        if let Some(contrast) = &options.contrast {
            media.push(json!({"name": "prefers-contrast", "value": contrast}));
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
        if options.bypass_service_workers || options.block_service_workers {
            self.execute("Network.setBypassServiceWorker", json!({"bypass": true}))
                .await?;
        }
        if options.block_service_workers {
            self.execute("Page.addScriptToEvaluateOnNewDocument", json!({"source": "(() => { if ('ServiceWorkerContainer' in globalThis) { ServiceWorkerContainer.prototype.register = async function() { console.warn('Service worker registration blocked by browser context policy'); }; } })();"})).await?;
        }
        if let Some(geo) = &options.geolocation {
            self.execute("Emulation.setGeolocationOverride", json!({"latitude": geo.latitude, "longitude": geo.longitude, "accuracy": geo.accuracy})).await?;
        }
        if !options.extra_http_headers.is_empty() {
            self.set_extra_http_headers(&options.extra_http_headers)
                .await?;
        }
        if let Some(credentials) = &options.http_credentials {
            self.install_http_auth(credentials.clone()).await?;
        }
        Ok(())
    }

    async fn install_http_auth(&self, credentials: HttpCredentials) -> Result<()> {
        let mut events = self.client().subscribe();
        let client = self.client().clone();
        let session = self.session_id().to_owned();
        let weak = Arc::downgrade(&self.inner);
        self.execute("Fetch.enable", json!({"patterns": [{"urlPattern": "*", "requestStage": "Request"}], "handleAuthRequests": true})).await?;
        let task = tokio::spawn(async move {
            let operation = async {
                let mut attempted = std::collections::HashSet::new();
                let mut network_requests = HashMap::<String, String>::new();
                loop {
                    let event = events.recv().await?;
                    if weak.strong_count() == 0 { break; }
                    if event.session_id.as_deref() != Some(&session) { continue; }
                    match event.method.as_str() {
                        "Fetch.requestPaused" => {
                            let request = event.params.get("requestId").and_then(Value::as_str).ok_or_else(|| CdpError::InvalidResponse("intercepted request missing ID".into()))?;
                            if let Some(network) = event.params.get("networkId").and_then(Value::as_str) { network_requests.insert(network.to_owned(), request.to_owned()); }
                            let mut params = json!({"requestId": request});
                            if credentials.send == HttpCredentialsSend::Always
                                && event.params.pointer("/request/url").and_then(Value::as_str).is_some_and(|url| credentials.matches_origin(url))
                            {
                                let headers = event.params.pointer("/request/headers").and_then(Value::as_object);
                                if !headers.is_some_and(|headers| headers.keys().any(|name| name.eq_ignore_ascii_case("authorization"))) {
                                    let mut headers: Vec<Value> = headers.into_iter().flat_map(|headers| headers.iter()).map(|(name, value)| json!({"name": name, "value": value})).collect();
                                    headers.push(json!({"name": "Authorization", "value": format!("Basic {}", STANDARD.encode(format!("{}:{}", credentials.username, credentials.password)))}));
                                    params["headers"] = json!(headers);
                                }
                            }
                            client.execute("Fetch.continueRequest", params, Some(&session)).await?;
                        }
                        "Fetch.authRequired" => {
                            let request = event.params.get("requestId").and_then(Value::as_str).ok_or_else(|| CdpError::InvalidResponse("authentication request missing ID".into()))?;
                            let challenge = event.params.get("authChallenge").unwrap_or(&Value::Null);
                            let allowed = challenge.get("source").and_then(Value::as_str) == Some("Server")
                                && challenge.get("origin").and_then(Value::as_str).is_some_and(|url| credentials.matches_origin(url));
                            let response = if !allowed { json!({"response": "Default"}) }
                                else if !attempted.insert(request.to_owned()) { json!({"response": "CancelAuth"}) }
                                else { json!({"response": "ProvideCredentials", "username": credentials.username, "password": credentials.password}) };
                            client.execute("Fetch.continueWithAuth", json!({"requestId": request, "authChallengeResponse": response}), Some(&session)).await?;
                        }
                        "Network.loadingFinished" | "Network.loadingFailed" => {
                            if let Some(network) = event.params.get("requestId").and_then(Value::as_str)
                                && let Some(request) = network_requests.remove(network)
                            { attempted.remove(&request); }
                        }
                        _ => {}
                    }
                }
                Ok::<(), CdpError>(())
            }.await;
            if let Err(error) = operation
                && let Some(page) = weak.upgrade()
            {
                *page
                    .event_failure
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(error);
            }
        });
        self.inner
            .tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(task.abort_handle());
        Ok(())
    }

    async fn initialize_worker(&self) -> Result<()> {
        self.execute("Runtime.enable", json!({})).await?;
        self.execute("Network.enable", json!({})).await?;
        let options = self.context().options();
        if options.user_agent.is_some() || options.locale.is_some() {
            let user_agent = match &options.user_agent {
                Some(value) => value.clone(),
                None => string_field(
                    &self
                        .client()
                        .execute("Browser.getVersion", json!({}), None)
                        .await?,
                    "userAgent",
                )?,
            };
            let mut params = json!({"userAgent": user_agent});
            if let Some(locale) = &options.locale {
                params["acceptLanguage"] = json!(locale);
            }
            self.execute("Network.setUserAgentOverride", params).await?;
        }
        if options.offline {
            self.set_offline(true).await?;
        }
        if !options.extra_http_headers.is_empty() {
            self.set_extra_http_headers(&options.extra_http_headers)
                .await?;
        }
        if let Some(credentials) = &options.http_credentials {
            self.install_http_auth(credentials.clone()).await?;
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
        let id = self.isolated_context_id().await?;
        let response = self.execute("Runtime.evaluate", json!({"expression": expression, "contextId": id, "awaitPromise": true, "returnByValue": true, "userGesture": true})).await?;
        evaluation_value(response)
    }

    async fn isolated_context_id(&self) -> Result<i64> {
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
        Ok(id)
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
        let mut metrics = json!({"width": viewport.width, "height": viewport.height, "deviceScaleFactor": viewport.device_scale_factor, "mobile": viewport.mobile});
        if let Some(screen) = &self.context().options().screen {
            metrics["screenWidth"] = json!(screen.width);
            metrics["screenHeight"] = json!(screen.height);
        }
        self.execute("Emulation.setDeviceMetricsOverride", metrics)
            .await?;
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
        let user_agent = match &self.context().options().user_agent {
            Some(agent) => agent.clone(),
            None => string_field(
                &self
                    .client()
                    .execute("Browser.getVersion", json!({}), None)
                    .await?,
                "userAgent",
            )?,
        };
        self.execute(
            "Network.setUserAgentOverride",
            json!({"userAgent": user_agent, "acceptLanguage": locale}),
        )
        .await?;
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
        let mut events = vec![crate::humanize::InputEvent::Move { x, y }];
        for click_count in 1..=count {
            events.push(crate::humanize::InputEvent::MouseDown {
                button,
                click_count,
            });
            events.push(crate::humanize::InputEvent::MouseUp {
                button,
                click_count,
            });
        }
        self.immediate_input(events).await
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
        self.immediate_input(key_chord(key)?).await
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
            steps: Vec::new(),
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

/// Strict CSS locators. Chaining retains query order and explicit index/text
/// filters. Single-element operations reject ambiguous matches.
#[derive(Clone, Debug)]
pub struct Locator {
    page: Page,
    selector: String,
    steps: Vec<LocatorStep>,
}

#[derive(Clone, Debug)]
enum LocatorStep {
    Descendant(String),
    Index(usize),
    Last,
    Text { text: String, exact: bool },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct BoundingBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LocatorState {
    Attached,
    Detached,
    Visible,
    Hidden,
}

// Resource cleanup survives cancellation of the operation that owns it. The
// command acts only on a remote object or waiter created by that operation.
struct CommandCleanup {
    client: CdpClient,
    session: String,
    method: &'static str,
    params: Option<Value>,
}
impl Drop for CommandCleanup {
    fn drop(&mut self) {
        if let Some(params) = self.params.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let client = self.client.clone();
            let session = self.session.clone();
            let method = self.method;
            runtime.spawn(async move {
                let _ = client.execute(method, params, Some(&session)).await;
            });
        }
    }
}

impl Locator {
    pub fn page(&self) -> &Page {
        &self.page
    }
    pub fn locator(&self, selector: impl Into<String>) -> Self {
        let mut next = self.clone();
        next.steps.push(LocatorStep::Descendant(selector.into()));
        next
    }
    pub fn nth(&self, index: usize) -> Self {
        let mut next = self.clone();
        next.steps.push(LocatorStep::Index(index));
        next
    }
    pub fn first(&self) -> Self {
        self.nth(0)
    }
    pub fn last(&self) -> Self {
        let mut next = self.clone();
        next.steps.push(LocatorStep::Last);
        next
    }
    pub fn filter_text(&self, text: impl Into<String>, exact: bool) -> Self {
        let mut next = self.clone();
        next.steps.push(LocatorStep::Text {
            text: text.into(),
            exact,
        });
        next
    }

    fn selection_script(&self) -> Result<String> {
        let mut expression = format!(
            "Array.from(document.querySelectorAll({}))",
            serde_json::to_string(&self.selector)?
        );
        for step in &self.steps {
            expression = match step {
                LocatorStep::Descendant(selector) => format!(
                    "Array.from(new Set(({expression}).flatMap(element => Array.from(element.querySelectorAll({})))))",
                    serde_json::to_string(selector)?
                ),
                LocatorStep::Index(index) => {
                    format!("({expression}).filter((_, index) => index === {index})")
                }
                LocatorStep::Last => format!("({expression}).slice(-1)"),
                LocatorStep::Text { text, exact } => format!(
                    "({expression}).filter(element => {{ const actual=(element.textContent || '').replace(/\\s+/g,' ').trim(); const wanted={}.replace(/\\s+/g,' ').trim(); return {}; }})",
                    serde_json::to_string(text)?,
                    if *exact {
                        "actual === wanted"
                    } else {
                        "actual.includes(wanted)"
                    }
                ),
            };
        }
        Ok(expression)
    }

    fn element_script(&self, body: &str) -> Result<String> {
        let selection = if self.steps.is_empty() {
            format!(
                "document.querySelectorAll({})",
                serde_json::to_string(&self.selector)?
            )
        } else {
            self.selection_script()?
        };
        Ok(format!(
            "(() => {{ const matches = {selection}; if (matches.length !== 1) throw new Error('Expected exactly one element, found ' + matches.length); const element = matches[0]; {body} }})()"
        ))
    }

    pub async fn count(&self) -> Result<u64> {
        let expression = if self.steps.is_empty() {
            format!(
                "document.querySelectorAll({}).length",
                serde_json::to_string(&self.selector)?
            )
        } else {
            format!("({}).length", self.selection_script()?)
        };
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
        let (x, y) = self.action_point(true).await?;
        self.page.mouse_click(x, y, "left", 1).await
    }

    async fn action_point(&self, enabled: bool) -> Result<(f64, f64)> {
        let body = format!(
            "element.scrollIntoView({{block:'center',inline:'center',behavior:'instant'}}); const r=element.getBoundingClientRect(), style=getComputedStyle(element); if (r.width<=0 || r.height<=0 || style.visibility!=='visible' || style.display==='none' || ({enabled} && (element.matches(':disabled') || element.closest('[aria-disabled=\"true\"]')))) throw new Error('Element is not actionable'); const left=Math.max(0,r.left), top=Math.max(0,r.top), right=Math.min(innerWidth,r.right), bottom=Math.min(innerHeight,r.bottom); if (right<=left || bottom<=top) throw new Error('Element is outside the viewport'); const x=(left+right)/2, y=(top+bottom)/2, hit=document.elementFromPoint(x,y); if (!hit || !(element===hit || element.contains(hit))) throw new Error('Element is obscured'); return {{x,y}};"
        );
        let point = self
            .page
            .evaluate_isolated(&self.element_script(&body)?)
            .await?;
        let x = point
            .get("x")
            .and_then(Value::as_f64)
            .ok_or_else(|| AutomationError::InvalidResponse("locator X missing".into()))?;
        let y = point
            .get("y")
            .and_then(Value::as_f64)
            .ok_or_else(|| AutomationError::InvalidResponse("locator Y missing".into()))?;
        Ok((x, y))
    }

    pub async fn fill(&self, value: &str) -> Result<()> {
        let body = format!(
            "const control=element instanceof HTMLLabelElement && element.control ? element.control : element; if (control.matches(':disabled') || control.readOnly || control.closest('[aria-disabled=\"true\"]')) throw new Error('Element is not editable'); control.focus(); if (control instanceof HTMLInputElement && ['date','time','datetime-local','month','week','range','color'].includes(control.type)) {{ control.value={}; if(control.value!=={}) throw new Error('Value is invalid for this input type'); control.dispatchEvent(new Event('input',{{bubbles:true}})); control.dispatchEvent(new Event('change',{{bubbles:true}})); return 'assigned'; }} if (control instanceof HTMLInputElement && !['text','search','url','tel','email','password','number'].includes(control.type)) throw new Error('Input does not accept text'); if (control instanceof HTMLInputElement || control instanceof HTMLTextAreaElement) control.select(); else if (control.isContentEditable) {{ const range=document.createRange(); range.selectNodeContents(control); const selection=getSelection(); selection.removeAllRanges(); selection.addRange(range); }} else throw new Error('Element is not an editable text control'); return 'selected';",
            serde_json::to_string(value)?,
            serde_json::to_string(value)?
        );
        let result = self
            .page
            .evaluate_isolated(&self.element_script(&body)?)
            .await?;
        if result == "assigned" {
            Ok(())
        } else if value.is_empty() {
            self.page.press("Backspace").await
        } else {
            self.page.insert_text(value).await
        }
    }

    pub async fn type_text(&self, text: &str) -> Result<()> {
        self.page.evaluate_isolated(&self.element_script("if (element.disabled || element.readOnly) throw new Error('Element is not editable'); element.focus(); return true;")?).await?;
        self.page.insert_text(text).await
    }

    pub async fn press(&self, key: &str) -> Result<()> {
        self.focus().await?;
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

    pub async fn all(&self) -> Result<Vec<Self>> {
        let count = usize::try_from(self.count().await?).map_err(|_| {
            AutomationError::InvalidResponse("locator count exceeds platform address space".into())
        })?;
        Ok((0..count).map(|index| self.nth(index)).collect())
    }

    pub async fn inner_text(&self) -> Result<String> {
        let value = self
            .page
            .evaluate_isolated(&self.element_script("return element.innerText;")?)
            .await?;
        value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| AutomationError::Evaluation("element has no innerText".into()))
    }

    pub async fn input_value(&self) -> Result<String> {
        let value = self.page.evaluate_isolated(&self.element_script("if (!(element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement || element instanceof HTMLSelectElement)) throw new Error('Element is not a form control'); return element.value;")?).await?;
        value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| AutomationError::InvalidResponse("control value is not a string".into()))
    }

    pub async fn all_text_contents(&self) -> Result<Vec<String>> {
        Ok(serde_json::from_value(
            self.page
                .evaluate_isolated(&format!(
                    "({}).map(element => element.textContent || '')",
                    self.selection_script()?
                ))
                .await?,
        )?)
    }

    async fn boolean(&self, body: &str) -> Result<bool> {
        self.page
            .evaluate_isolated(&self.element_script(body)?)
            .await?
            .as_bool()
            .ok_or_else(|| AutomationError::InvalidResponse("element state is not boolean".into()))
    }
    pub async fn is_enabled(&self) -> Result<bool> {
        self.boolean(
            "return !element.matches(':disabled') && !element.closest('[aria-disabled=\"true\"]');",
        )
        .await
    }
    pub async fn is_disabled(&self) -> Result<bool> {
        Ok(!self.is_enabled().await?)
    }
    pub async fn is_editable(&self) -> Result<bool> {
        self.boolean("return !element.matches(':disabled') && !element.readOnly && !element.closest('[aria-disabled=\"true\"]') && (element.isContentEditable || element instanceof HTMLTextAreaElement || (element instanceof HTMLInputElement && !['button','checkbox','file','hidden','image','radio','reset','submit'].includes(element.type)));").await
    }
    pub async fn is_checked(&self) -> Result<bool> {
        self.boolean("if (!(element instanceof HTMLInputElement) || !['checkbox','radio'].includes(element.type)) throw new Error('Element is not a checkbox/radio'); return element.checked;").await
    }
    pub async fn is_visible(&self) -> Result<bool> {
        let expression = format!(
            "(() => {{ const matches={}; if(matches.length>1) throw new Error('Expected at most one element, found '+matches.length); if(!matches.length) return false; const r=matches[0].getBoundingClientRect(), style=getComputedStyle(matches[0]); return r.width>0 && r.height>0 && style.visibility==='visible' && style.display!=='none'; }})()",
            self.selection_script()?
        );
        self.page
            .evaluate_isolated(&expression)
            .await?
            .as_bool()
            .ok_or_else(|| AutomationError::InvalidResponse("visibility is not boolean".into()))
    }
    pub async fn is_hidden(&self) -> Result<bool> {
        Ok(!self.is_visible().await?)
    }

    pub async fn bounding_box(&self) -> Result<Option<BoundingBox>> {
        let value = self.page.evaluate_isolated(&self.element_script("const r=element.getBoundingClientRect(), style=getComputedStyle(element); if(r.width<=0 || r.height<=0 || style.visibility!=='visible' || style.display==='none') return null; return {x:r.x,y:r.y,width:r.width,height:r.height};")?).await?;
        Ok(serde_json::from_value(value)?)
    }
    pub async fn hover(&self) -> Result<()> {
        let (x, y) = self.action_point(false).await?;
        self.page.mouse_move(x, y).await
    }
    pub async fn dblclick(&self) -> Result<()> {
        let (x, y) = self.action_point(true).await?;
        self.page.mouse_click(x, y, "left", 2).await
    }
    pub async fn focus(&self) -> Result<()> {
        self.page
            .evaluate_isolated(&self.element_script("const control=element instanceof HTMLLabelElement && element.control ? element.control : element; if(control.matches(':disabled')) throw new Error('Element is disabled'); control.focus(); if(document.activeElement!==control && !control.contains(document.activeElement)) throw new Error('Element could not receive focus'); return true;")?)
            .await?;
        Ok(())
    }
    pub async fn blur(&self) -> Result<()> {
        self.page
            .evaluate_isolated(&self.element_script("element.blur(); return true;")?)
            .await?;
        Ok(())
    }
    pub async fn clear(&self) -> Result<()> {
        self.fill("").await
    }
    pub async fn scroll_into_view(&self) -> Result<()> {
        self.page.evaluate_isolated(&self.element_script("element.scrollIntoView({block:'center',inline:'center',behavior:'instant'}); return true;")?).await?;
        Ok(())
    }
    pub async fn select_text(&self) -> Result<()> {
        self.page.evaluate_isolated(&self.element_script("element.focus(); if(element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement) element.select(); else { const range=document.createRange(); range.selectNodeContents(element); const selection=getSelection(); selection.removeAllRanges(); selection.addRange(range); } return true;")?).await?;
        Ok(())
    }

    /// The supplied JavaScript function receives the selected element and a JSON
    /// argument in the page realm, so page application globals remain available.
    pub async fn evaluate(&self, function: &str, argument: Value) -> Result<Value> {
        self.page
            .evaluate(&self.element_script(&format!(
                "return ({function})(element, {});",
                javascript_json(&argument)?
            ))?)
            .await
    }
    pub async fn evaluate_all(&self, function: &str, argument: Value) -> Result<Value> {
        self.page
            .evaluate(&format!(
                "({function})({}, {})",
                self.selection_script()?,
                javascript_json(&argument)?
            ))
            .await
    }

    /// Dispatch a synthetic DOM event; trusted pointer/key actions use CDP input.
    pub async fn dispatch_event(&self, event: &str, init: Value) -> Result<()> {
        if event.is_empty() || !init.is_object() {
            return Err(AutomationError::InvalidOption(
                "event name must be nonempty and event options an object".into(),
            ));
        }
        let kind = match event {
            "click" | "dblclick" | "mousedown" | "mouseup" | "mousemove" | "mouseover"
            | "mouseout" | "mouseenter" | "mouseleave" | "contextmenu" => "MouseEvent",
            "keydown" | "keyup" | "keypress" => "KeyboardEvent",
            "pointerdown" | "pointerup" | "pointermove" | "pointerover" | "pointerout"
            | "pointerenter" | "pointerleave" | "pointercancel" => "PointerEvent",
            "focus" | "blur" | "focusin" | "focusout" => "FocusEvent",
            "input" | "beforeinput" => "InputEvent",
            "wheel" => "WheelEvent",
            _ if init.get("detail").is_some() => "CustomEvent",
            _ => "Event",
        };
        self.page.evaluate_isolated(&self.element_script(&format!("element.dispatchEvent(new {kind}({}, {{bubbles:true,cancelable:true,composed:true,...{}}})); return true;", serde_json::to_string(event)?, javascript_json(&init)?))?).await?;
        Ok(())
    }

    /// Select existing files through the browser's native file-input command.
    /// An empty slice clears the selection and dispatches input/change events.
    /// Paths are validated before dispatch.
    pub async fn set_input_files(&self, files: &[PathBuf]) -> Result<()> {
        if files.is_empty() {
            // Chromium's DOM.setFileInputFiles with an empty path list can be a
            // no-op. Use the DOM's empty FileList operation, as the upstream
            // automation adapter does, and notify the page of the real change.
            self.page
                .evaluate_isolated(&self.element_script("if(!(element instanceof HTMLInputElement) || element.type!=='file') throw new Error('Element is not a file input'); element.files = new DataTransfer().files; element.dispatchEvent(new Event('input', {bubbles:true,composed:true})); element.dispatchEvent(new Event('change', {bubbles:true})); return true;")?)
                .await?;
            return Ok(());
        }
        let mut paths = Vec::with_capacity(files.len());
        for file in files {
            let path = tokio::fs::canonicalize(file).await?;
            if !tokio::fs::metadata(&path).await?.is_file() {
                return Err(AutomationError::InvalidOption(
                    "input file must be a regular file".into(),
                ));
            }
            paths.push(
                path.to_str()
                    .ok_or_else(|| {
                        AutomationError::InvalidOption("input path is not valid Unicode".into())
                    })?
                    .to_owned(),
            );
        }
        let context = self.page.isolated_context_id().await?;
        let expression = self.element_script(&format!("if(!(element instanceof HTMLInputElement) || element.type!=='file') throw new Error('Element is not a file input'); if(!element.multiple && {}>1) throw new Error('File input does not accept multiple files'); return element;", paths.len()))?;
        let response = self
            .page
            .execute(
                "Runtime.evaluate",
                json!({"expression": expression, "contextId": context, "returnByValue": false}),
            )
            .await?;
        if response.get("exceptionDetails").is_some() {
            evaluation_value(response)?;
            return Err(AutomationError::InvalidResponse(
                "file input evaluation failed".into(),
            ));
        }
        let object = response
            .pointer("/result/objectId")
            .and_then(Value::as_str)
            .ok_or_else(|| AutomationError::InvalidResponse("file input handle missing".into()))?
            .to_owned();
        let release = json!({"objectId": object});
        let mut cleanup = CommandCleanup {
            client: self.page.client().clone(),
            session: self.page.session_id().to_owned(),
            method: "Runtime.releaseObject",
            params: Some(release.clone()),
        };
        let operation = self
            .page
            .execute(
                "DOM.setFileInputFiles",
                json!({"objectId": object, "files": paths}),
            )
            .await;
        let released = self.page.execute("Runtime.releaseObject", release).await;
        if released.is_ok() {
            cleanup.params = None;
        }
        operation?;
        released?;
        Ok(())
    }

    /// Observe DOM/layout changes without repeated polling. Cancellation also
    /// removes the isolated-world observers and timer owned by this wait.
    pub async fn wait_for(&self, state: LocatorState, timeout: Duration) -> Result<()> {
        if timeout.as_millis() > i32::MAX as u128 {
            return Err(AutomationError::InvalidOption(
                "locator timeout exceeds the browser timer range".into(),
            ));
        }
        static NEXT_WAITER: AtomicU64 = AtomicU64::new(1);
        let token = NEXT_WAITER.fetch_add(1, Ordering::Relaxed).to_string();
        let token = serde_json::to_string(&token)?;
        let context = self.page.isolated_context_id().await?;
        let condition = match state {
            LocatorState::Attached => "element !== undefined",
            LocatorState::Detached => "element === undefined",
            LocatorState::Visible => "visible",
            LocatorState::Hidden => "!visible",
        };
        let expression = format!(
            r#"new Promise((resolve,reject) => {{
            const symbol=Symbol.for('noxviola.locator.waits');
            const waits=globalThis[symbol] || (globalThis[symbol]=new Map());
            const token={token}; let done=false, timer;
            const seen=new WeakSet();
            const finish=(error) => {{ if(done) return; done=true; observer.disconnect(); resize.disconnect(); clearTimeout(timer); document.removeEventListener('transitionend',check,true); document.removeEventListener('animationend',check,true); window.removeEventListener('resize',check); waits.delete(token); error ? reject(error) : resolve(true); }};
            const check=() => {{ try {{ const matches={selection}; if(matches.length>1) throw new Error('Expected at most one element, found '+matches.length); const element=matches[0]; let visible=false; if(element) {{ if(!seen.has(element)) {{ seen.add(element); resize.observe(element); }} const r=element.getBoundingClientRect(), style=getComputedStyle(element); visible=r.width>0 && r.height>0 && style.visibility==='visible' && style.display!=='none'; }} if({condition}) finish(); }} catch(error) {{ finish(error); }} }};
            const observer=new MutationObserver(check), resize=new ResizeObserver(check);
            waits.set(token,()=>finish(new Error('Locator wait cancelled')));
            observer.observe(document,{{subtree:true,childList:true,attributes:true,characterData:true}});
            document.addEventListener('transitionend',check,true); document.addEventListener('animationend',check,true); window.addEventListener('resize',check);
            timer=setTimeout(()=>finish(new Error('Locator wait timed out')),{millis}); check();
        }})"#,
            selection = self.selection_script()?,
            millis = timeout.as_millis()
        );
        let mut cleanup = CommandCleanup {
            client: self.page.client().clone(),
            session: self.page.session_id().to_owned(),
            method: "Runtime.evaluate",
            params: Some(
                json!({"expression": format!("globalThis[Symbol.for('noxviola.locator.waits')]?.get({token})?.()"), "contextId": context, "returnByValue": true}),
            ),
        };
        let response = self.page.client().execute_with_timeout("Runtime.evaluate", json!({"expression": expression, "contextId": context, "awaitPromise": true, "returnByValue": true}), Some(self.page.session_id()), timeout.saturating_add(Duration::from_secs(1))).await?;
        cleanup.params = None;
        evaluation_value(response)?;
        Ok(())
    }

    /// Await a DOM change, without a timer-based polling loop. A timeout remains
    /// explicit; the observer disconnects on success, timeout, or navigation.
    pub async fn wait_for_attached(&self, timeout: Duration) -> Result<()> {
        self.wait_for(LocatorState::Attached, timeout).await
    }
}

fn javascript_json(value: &Value) -> Result<String> {
    // Object-literal __proto__ has special JavaScript semantics. JSON.parse
    // preserves it as an ordinary own data property, including nested objects.
    Ok(format!(
        "JSON.parse({})",
        serde_json::to_string(&serde_json::to_string(value)?)?
    ))
}

fn modifier_bit(code: &str) -> u8 {
    match code {
        "AltLeft" | "AltRight" => 1,
        "ControlLeft" | "ControlRight" => 2,
        "MetaLeft" | "MetaRight" => 4,
        "ShiftLeft" | "ShiftRight" => 8,
        _ => 0,
    }
}

fn key_chord(chord: &str) -> Result<Vec<crate::humanize::InputEvent>> {
    use crate::humanize::{InputEvent, Key};
    let (prefix, key_name) = if chord == "+" {
        ("", "+")
    } else if let Some(prefix) = chord.strip_suffix("++") {
        (prefix, "+")
    } else {
        chord.rsplit_once('+').unwrap_or(("", chord))
    };
    if key_name.is_empty() {
        return Err(AutomationError::InvalidOption(
            "key chord requires a final key".into(),
        ));
    }
    let mut keys = Vec::<Key>::new();
    let mut mask = 0;
    for name in prefix.split('+').filter(|_| !prefix.is_empty()) {
        let name = if name == "ControlOrMeta" {
            if cfg!(target_os = "macos") {
                "Meta"
            } else {
                "Control"
            }
        } else {
            name
        };
        let key = Key::named(name).map_err(|_| {
            AutomationError::InvalidOption("key chord prefix must name a modifier".into())
        })?;
        let bit = modifier_bit(&key.code);
        if bit == 0 || mask & bit != 0 {
            return Err(AutomationError::InvalidOption(
                "key chord contains a non-modifier or repeated modifier".into(),
            ));
        }
        mask |= bit;
        keys.push(key);
    }
    let named = if key_name == "ControlOrMeta" {
        if cfg!(target_os = "macos") {
            "Meta"
        } else {
            "Control"
        }
    } else {
        key_name
    };
    let (mut key, requires_shift) = if let Ok(key) = Key::named(named) {
        (key, false)
    } else {
        let text = if key_name == "Space" {
            " "
        } else if key_name.len() == 4 && key_name.starts_with("Key") {
            &key_name[3..]
        } else if key_name.len() == 6 && key_name.starts_with("Digit") {
            &key_name[5..]
        } else {
            key_name
        };
        let mut characters = text.chars();
        let Some(mut ch) = characters.next() else {
            return Err(AutomationError::InvalidOption("empty key".into()));
        };
        if characters.next().is_some() {
            return Err(AutomationError::InvalidOption(
                "unsupported key; use key_event for engine-specific physical keys".into(),
            ));
        }
        if ch.is_ascii_alphabetic() && (mask != 0 || key_name.starts_with("Key")) {
            ch = if mask & 8 != 0 {
                ch.to_ascii_uppercase()
            } else {
                ch.to_ascii_lowercase()
            };
        }
        if mask & 8 != 0 {
            ch = match ch {
                '1' => '!',
                '2' => '@',
                '3' => '#',
                '4' => '$',
                '5' => '%',
                '6' => '^',
                '7' => '&',
                '8' => '*',
                '9' => '(',
                '0' => ')',
                '`' => '~',
                '-' => '_',
                '=' => '+',
                '[' => '{',
                ']' => '}',
                '\\' => '|',
                ';' => ':',
                '\'' => '"',
                ',' => '<',
                '.' => '>',
                '/' => '?',
                other => other,
            };
        }
        Key::character(ch).ok_or_else(|| {
            AutomationError::InvalidOption(
                "character has no supported physical key; use insert_text for Unicode text".into(),
            )
        })?
    };
    if requires_shift && mask & 8 == 0 {
        keys.push(Key::named("Shift").expect("built-in modifier"));
        mask |= 8;
    }
    if modifier_bit(&key.code) & mask != 0 {
        return Err(AutomationError::InvalidOption(
            "key chord repeats its final modifier".into(),
        ));
    }
    if mask & 7 != 0 {
        key.text = None;
    }
    keys.push(key);
    let mut events = Vec::with_capacity(keys.len() * 2);
    let mut held = 0;
    for key in &keys {
        held |= modifier_bit(&key.code);
        events.push(InputEvent::KeyDown {
            key: key.key.clone(),
            code: key.code.clone(),
            text: key.text.clone(),
            modifiers: held,
        });
    }
    for key in keys.into_iter().rev() {
        held &= !modifier_bit(&key.code);
        events.push(InputEvent::KeyUp {
            key: key.key,
            code: key.code,
            modifiers: held,
        });
    }
    Ok(events)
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

#[cfg(test)]
mod remote_target_tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::{net::TcpListener, sync::mpsc};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    #[test]
    fn key_chords_form_balanced_native_plans_and_preserve_shortcut_modifiers() {
        use crate::humanize::{InputEvent, InputPlan, TimedInput};
        for chord in [
            "Control+A",
            "Shift+Tab",
            "ControlOrMeta+Shift+KeyP",
            "+",
            "Control++",
            "Shift+1",
            "A",
            "Space",
            "PageDown",
        ] {
            let events = key_chord(chord).unwrap();
            InputPlan {
                duration_ms: 0,
                events: events
                    .into_iter()
                    .map(|event| TimedInput { at_ms: 0, event })
                    .collect(),
            }
            .validate()
            .unwrap();
        }
        let shortcut = key_chord("Control+A").unwrap();
        assert!(
            matches!(&shortcut[1], InputEvent::KeyDown { key, code, text: None, modifiers: 2 } if key=="a" && code=="KeyA")
        );
        assert!(matches!(
            shortcut.last(),
            Some(InputEvent::KeyUp { modifiers: 0, .. })
        ));
        let shifted = key_chord("Shift+1").unwrap();
        assert!(
            matches!(&shifted[1], InputEvent::KeyDown { key, code, text: Some(text), modifiers: 8 } if key=="!" && code=="Digit1" && text=="!")
        );
        for invalid in [
            "",
            "Control+",
            "Control+Control+A",
            "Enter+A",
            "unmapped-key",
            "🦀",
        ] {
            assert!(
                key_chord(invalid).is_err(),
                "accepted invalid physical chord {invalid}"
            );
        }
    }

    fn attached(session: &str, target: &str, context: &str) -> Value {
        json!({"method": "Target.attachedToTarget", "params": {"sessionId": session, "waitingForDebugger": true,
            "targetInfo": {"targetId": target, "type": "page", "browserContextId": context, "url": "about:blank"}}})
    }

    #[tokio::test]
    async fn remote_defaults_precede_resume_and_context_storage_is_not_replayed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "ws://{}/devtools/browser/fixture",
            listener.local_addr().unwrap()
        );
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let recorded = requests.clone();
        let (emit, mut incoming) = mpsc::unbounded_channel::<Value>();
        let (observed, mut commands) = mpsc::unbounded_channel::<Value>();
        let wire = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(tcp).await.unwrap();
            loop {
                tokio::select! {
                    event = incoming.recv() => if let Some(event) = event { socket.send(Message::Text(event.to_string().into())).await.unwrap(); } else { break; },
                    message = socket.next() => {
                        let Some(Ok(Message::Text(text))) = message else { break; };
                        let request: Value = serde_json::from_str(&text).unwrap(); recorded.lock().unwrap().push(request.clone());
                        let method = request["method"].as_str().unwrap();
                        let result = match method {
                            "Browser.getVersion" => json!({"userAgent": "Fixture/1.0"}),
                            "Target.getBrowserContexts" => json!({"browserContextIds": ["ctx-a", "ctx-b"]}),
                            "Target.getTargetInfo" => json!({"targetInfo": {"targetId": "browser", "type": "browser"}}),
                            _ => json!({}),
                        };
                        if method == "Target.setAutoAttach" && request.get("sessionId").is_none() && request["params"]["autoAttach"] == true { socket.send(Message::Text(attached("default-session", "default-page", "opaque-default").to_string().into())).await.unwrap(); }
                        socket.send(Message::Text(json!({"id": request["id"], "result": result}).to_string().into())).await.unwrap(); let _ = observed.send(request);
                    }
                }
            }
        });
        let client = CdpClient::connect(&endpoint, CdpOptions::default())
            .await
            .unwrap();
        let browser = Browser::from_client(client.clone());
        let context = browser
            .default_context(ContextOptions {
                viewport: Some(Viewport {
                    width: 800,
                    height: 600,
                    device_scale_factor: 2.0,
                    mobile: false,
                }),
                timezone: Some("America/Denver".into()),
                locale: Some("fr-FR".into()),
                offline: true,
                permissions: vec!["geolocation".into()],
                extra_http_headers: BTreeMap::from([("X-Default".into(), "applied".into())]),
                storage_state: Some(StorageState {
                    cookies: vec![
                        json!({"name": "saved", "value": "once", "url": "https://fixture.test"}),
                    ],
                    origins: Vec::new(),
                }),
                ..Default::default()
            })
            .await
            .unwrap();
        let bridge = RemoteTargetDefaults::start(
            &browser,
            &context,
            Some(false),
            None,
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        emit.send(attached("session-a1", "page-a1", "ctx-a"))
            .unwrap();
        emit.send(attached("session-a2", "page-a2", "ctx-a"))
            .unwrap();
        emit.send(attached("session-b1", "page-b1", "ctx-b"))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut resumed = std::collections::HashSet::new();
            while resumed.len() != 4 {
                let command = commands.recv().await.unwrap();
                if command["method"] == "Runtime.runIfWaitingForDebugger" {
                    resumed.insert(command["sessionId"].as_str().unwrap().to_owned());
                }
            }
        })
        .await
        .unwrap();
        {
            let requests = requests.lock().unwrap();
            for session in ["default-session", "session-a1", "session-a2", "session-b1"] {
                let sequence: Vec<_> = requests
                    .iter()
                    .filter(|request| request["sessionId"] == session)
                    .collect();
                let resumed = sequence
                    .iter()
                    .position(|request| request["method"] == "Runtime.runIfWaitingForDebugger")
                    .unwrap();
                for method in [
                    "Emulation.setFocusEmulationEnabled",
                    "Emulation.setDeviceMetricsOverride",
                    "Emulation.setTimezoneOverride",
                    "Emulation.setLocaleOverride",
                    "Network.setUserAgentOverride",
                    "Network.emulateNetworkConditions",
                    "Network.setExtraHTTPHeaders",
                    "Target.setAutoAttach",
                ] {
                    assert!(
                        sequence
                            .iter()
                            .position(|request| request["method"] == method)
                            .unwrap()
                            < resumed,
                        "{method} ran after {session} resumed"
                    );
                }
                let language = sequence
                    .iter()
                    .find(|request| request["method"] == "Network.setUserAgentOverride")
                    .unwrap();
                assert_eq!(language["params"]["acceptLanguage"], "fr-FR");
                assert_eq!(language["params"]["userAgent"], "Fixture/1.0");
            }
            for context in ["ctx-a", "ctx-b"] {
                for method in [
                    "Storage.setCookies",
                    "Browser.grantPermissions",
                    "Browser.setDownloadBehavior",
                ] {
                    assert_eq!(
                        requests
                            .iter()
                            .filter(|request| request["method"] == method
                                && request["params"]["browserContextId"] == context)
                            .count(),
                        1,
                        "{method} must not replay on each page"
                    );
                }
            }
        }
        drop(bridge);
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(command) = commands.recv().await {
                if command["method"] == "Target.setAutoAttach"
                    && command["params"]["autoAttach"] == false
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(
            !requests.lock().unwrap().iter().any(|request| matches!(
                request["method"].as_str(),
                Some("Target.closeTarget" | "Target.disposeBrowserContext")
            )),
            "defaults attachments must not dispose externally owned targets"
        );
        client.close();
        drop(emit);
        wire.await.unwrap();
    }
}
