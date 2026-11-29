//! Validated, serializable browser launch intent.
//!
//! Fingerprint switches describe requirements of a patched engine. Producing a
//! switch is not evidence that an arbitrary browser implements that switch.

use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::BTreeMap, fmt, net::IpAddr, path::PathBuf};
use thiserror::Error;
use url::Url;

pub const SEED_MIN: u32 = 10_000;
pub const SEED_MAX: u32 = 99_999;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid proxy: {0}")]
    Proxy(&'static str),
    #[error("fingerprint seed must be a nonzero unsigned 32-bit integer")]
    Seed,
    #[error("the operating system could not supply fingerprint randomness: {0}")]
    Random(String),
    #[error("invalid browser option: {0}")]
    Option(&'static str),
    #[error("the requested browser argument is owned by the session manager: {0}")]
    ManagedArgument(String),
    #[error("GeoIP was requested but {0} was not resolved")]
    GeoIp(&'static str),
    #[error("extension path is invalid: {0}")]
    Extension(&'static str),
    #[error("extension inspection failed: {0}")]
    ExtensionIo(#[from] std::io::Error),
}

/// Explicit seeds may cover the full nonzero u32 domain. Automatically generated
/// and persisted seeds use CloakBrowser's interoperable 10,000..=99,999 range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct FingerprintSeed(u32);

impl FingerprintSeed {
    pub fn new(value: u32) -> Result<Self, ConfigError> {
        if value == 0 {
            Err(ConfigError::Seed)
        } else {
            Ok(Self(value))
        }
    }

    pub fn value(self) -> u32 {
        self.0
    }

    pub fn random() -> Result<Self, ConfigError> {
        let span = SEED_MAX - SEED_MIN + 1;
        let threshold = span.wrapping_neg() % span;
        loop {
            let mut bytes = [0; 4];
            getrandom::fill(&mut bytes).map_err(|e| ConfigError::Random(e.to_string()))?;
            let value = u32::from_le_bytes(bytes);
            if value >= threshold {
                return Ok(Self(SEED_MIN + value % span));
            }
        }
    }
}

impl<'de> Deserialize<'de> for FingerprintSeed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(u32::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for FingerprintSeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Proxy credentials are held separately from the endpoint, never in launch
/// arguments or Debug output. Serialization is intentional configuration export
/// and does contain the credentials: protect exported configuration as a secret.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct ProxyConfig {
    pub server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bypass: String,
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("server", &self.redacted_endpoint())
            .field("username", &self.username.as_ref().map(|_| "[redacted]"))
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .field("bypass", &self.bypass)
            .finish()
    }
}

impl ProxyConfig {
    pub fn parse(value: &str) -> Result<Self, ConfigError> {
        Self::from_parts(value, None, None, "")
    }

    pub fn from_parts(
        server: &str,
        username: Option<String>,
        password: Option<String>,
        bypass: &str,
    ) -> Result<Self, ConfigError> {
        if server.trim() != server || server.is_empty() || server.chars().any(char::is_control) {
            return Err(ConfigError::Proxy(
                "empty endpoint or whitespace/control characters",
            ));
        }
        let source = if server.contains("://") {
            server.to_owned()
        } else {
            format!("http://{server}")
        };
        let parsed = Url::parse(&source).map_err(|_| ConfigError::Proxy("malformed URL"))?;
        if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h") {
            return Err(ConfigError::Proxy(
                "supported schemes are HTTP, HTTPS, SOCKS5 and SOCKS5H",
            ));
        }
        if parsed.host_str().is_none()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || !matches!(parsed.path(), "" | "/")
            || parsed.port() == Some(0)
        {
            return Err(ConfigError::Proxy(
                "endpoint requires a host and cannot contain a path, query, fragment or port zero",
            ));
        }
        let inline_auth = source
            .split_once("://")
            .and_then(|(_, authority)| authority.split(['/', '?', '#']).next())
            .and_then(|authority| authority.rsplit_once('@').map(|(auth, _)| auth));
        let inline_username = inline_auth
            .is_some()
            .then(|| percent_decode(parsed.username()))
            .transpose()?;
        // Url normalizes `user:@host` to `user@host`. Keep a present-but-empty
        // password distinct from an absent one, as the upstream wrappers do.
        let inline_password = inline_auth
            .and_then(|auth| auth.split_once(':').map(|(_, password)| password))
            .map(percent_decode)
            .transpose()?;
        let username = username.or(inline_username);
        let password = password.or(inline_password);
        if username.as_deref().is_some_and(has_line_controls)
            || password.as_deref().is_some_and(has_line_controls)
            || bypass.chars().any(char::is_control)
        {
            return Err(ConfigError::Proxy(
                "credentials and bypass rules cannot contain line/control separators",
            ));
        }
        if password.is_some() && username.is_none() {
            return Err(ConfigError::Proxy(
                "a password requires a username (which may be empty)",
            ));
        }
        let host = parsed.host().expect("host checked").to_string();
        let port = parsed
            .port()
            .map_or_else(String::new, |port| format!(":{port}"));
        Ok(Self {
            server: format!("{}://{host}{port}", parsed.scheme()),
            username,
            password,
            bypass: bypass.to_owned(),
        })
    }

    /// Revalidate public fields before forwarding them to a transport adapter.
    pub fn normalized(&self) -> Result<Self, ConfigError> {
        Self::from_parts(
            &self.server,
            self.username.clone(),
            self.password.clone(),
            &self.bypass,
        )
    }

    pub fn has_credentials(&self) -> bool {
        self.username.is_some() || self.password.is_some()
    }

    pub fn is_socks(&self) -> bool {
        self.server.starts_with("socks5://") || self.server.starts_with("socks5h://")
    }

    /// Use only at a proxy-aware transport boundary, never for process argv/logs.
    pub fn authenticated_url(&self) -> Result<Url, ConfigError> {
        let normalized = self.normalized()?;
        let mut url =
            Url::parse(&normalized.server).map_err(|_| ConfigError::Proxy("malformed endpoint"))?;
        if let Some(username) = &normalized.username {
            url.set_username(username)
                .map_err(|_| ConfigError::Proxy("cannot encode username"))?;
        }
        if let Some(password) = &normalized.password {
            url.set_password(Some(password))
                .map_err(|_| ConfigError::Proxy("cannot encode password"))?;
        }
        Ok(url)
    }

    fn redacted_endpoint(&self) -> String {
        // Public fields can be constructed manually; never trust them in Debug.
        Self::parse(&self.server)
            .map(|proxy| proxy.server)
            .unwrap_or_else(|_| "[invalid proxy endpoint]".to_owned())
    }
}

impl<'de> Deserialize<'de> for ProxyConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Input {
            Url(String),
            Fields {
                server: String,
                username: Option<String>,
                password: Option<String>,
                #[serde(default)]
                bypass: String,
            },
        }
        match Input::deserialize(deserializer)? {
            Input::Url(url) => Self::parse(&url),
            Input::Fields {
                server,
                username,
                password,
                bypass,
            } => Self::from_parts(&server, username, password, &bypass),
        }
        .map_err(serde::de::Error::custom)
    }
}

fn has_line_controls(value: &str) -> bool {
    value.chars().any(char::is_control)
}

fn percent_decode(value: &str) -> Result<String, ConfigError> {
    let mut decoded = Vec::with_capacity(value.len());
    let mut bytes = value.as_bytes().iter().copied();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            decoded.push(byte);
            continue;
        }
        let high = bytes.next().and_then(hex);
        let low = bytes.next().and_then(hex);
        match (high, low) {
            (Some(high), Some(low)) => decoded.push(high * 16 + low),
            _ => {
                return Err(ConfigError::Proxy(
                    "malformed percent-encoding in credentials",
                ));
            }
        }
    }
    String::from_utf8(decoded).map_err(|_| ConfigError::Proxy("credentials must be valid UTF-8"))
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Geolocation {
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default)]
    pub accuracy: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ContextOptions {
    pub user_agent: Option<String>,
    /// None preserves the native viewport instead of imposing an emulated size.
    pub viewport: Option<Viewport>,
    pub no_viewport: bool,
    pub color_scheme: Option<String>,
    pub permissions: Vec<String>,
    pub extra_http_headers: BTreeMap<String, String>,
    /// Either a Playwright storage-state object or a path string.
    pub storage_state: Option<serde_json::Value>,
    pub geolocation: Option<Geolocation>,
    pub offline: bool,
    pub java_script_enabled: Option<bool>,
    pub ignore_https_errors: bool,
    pub accept_downloads: Option<bool>,
    pub device_scale_factor: Option<f64>,
    pub is_mobile: bool,
    pub has_touch: bool,
    pub reduced_motion: Option<String>,
    pub forced_colors: Option<String>,
    pub base_url: Option<String>,
    /// Retain unknown requested options so adapters can reject unsupported ones
    /// explicitly instead of silently discarding configuration on load/save.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl ContextOptions {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self
            .viewport
            .as_ref()
            .is_some_and(|v| v.width == 0 || v.height == 0)
        {
            return Err(ConfigError::Option(
                "viewport width and height must be nonzero",
            ));
        }
        if self
            .device_scale_factor
            .is_some_and(|factor| !factor.is_finite() || factor <= 0.0)
        {
            return Err(ConfigError::Option(
                "device_scale_factor must be finite and positive",
            ));
        }
        if self.geolocation.as_ref().is_some_and(|g| {
            !g.latitude.is_finite()
                || !(-90.0..=90.0).contains(&g.latitude)
                || !g.longitude.is_finite()
                || !(-180.0..=180.0).contains(&g.longitude)
                || !g.accuracy.is_finite()
                || g.accuracy < 0.0
        }) {
            return Err(ConfigError::Option(
                "geolocation coordinates or accuracy are invalid",
            ));
        }
        if self
            .color_scheme
            .as_deref()
            .is_some_and(|v| !["light", "dark", "no-preference"].contains(&v))
        {
            return Err(ConfigError::Option(
                "color_scheme must be light, dark or no-preference",
            ));
        }
        if self
            .reduced_motion
            .as_deref()
            .is_some_and(|v| !["reduce", "no-preference"].contains(&v))
        {
            return Err(ConfigError::Option(
                "reduced_motion must be reduce or no-preference",
            ));
        }
        if self
            .forced_colors
            .as_deref()
            .is_some_and(|v| !["active", "none"].contains(&v))
        {
            return Err(ConfigError::Option("forced_colors must be active or none"));
        }
        if self.extra_http_headers.iter().any(|(name, value)| {
            name.is_empty() || !name.bytes().all(is_header_token) || has_line_controls(value)
        }) {
            return Err(ConfigError::Option(
                "HTTP header names or values are invalid",
            ));
        }
        if self.user_agent.as_deref().is_some_and(has_line_controls) {
            return Err(ConfigError::Option(
                "user_agent cannot contain control characters",
            ));
        }
        if let Some(base_url) = &self.base_url {
            let parsed =
                Url::parse(base_url).map_err(|_| ConfigError::Option("base_url is invalid"))?;
            if !["http", "https"].contains(&parsed.scheme()) || parsed.host_str().is_none() {
                return Err(ConfigError::Option("base_url must be an HTTP(S) URL"));
            }
        }
        Ok(())
    }
}

fn is_header_token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GeoLocation {
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub exit_ip: Option<IpAddr>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LaunchOptions {
    pub headless: bool,
    pub proxy: Option<ProxyConfig>,
    #[serde(alias = "extra_args")]
    pub args: Vec<String>,
    pub stealth_args: bool,
    pub fingerprint_seed: Option<FingerprintSeed>,
    pub timezone: Option<String>,
    /// The upstream Python API accepts both names; `timezone` wins if both exist.
    pub timezone_id: Option<String>,
    pub locale: Option<String>,
    pub geoip: bool,
    pub extension_paths: Vec<PathBuf>,
    pub start_maximized: bool,
    /// Sandboxing stays enabled by default. A platform-specific adapter must
    /// explicitly opt out when its execution environment requires it.
    pub sandbox: bool,
    pub context: ContextOptions,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            headless: true,
            proxy: None,
            args: Vec::new(),
            stealth_args: true,
            fingerprint_seed: None,
            timezone: None,
            timezone_id: None,
            locale: None,
            geoip: false,
            extension_paths: Vec::new(),
            start_maximized: true,
            sandbox: true,
            context: ContextOptions::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PreparedLaunch {
    pub headless: bool,
    pub args: Vec<String>,
    pub context: ContextOptions,
    pub proxy: Option<ProxyConfig>,
    pub fingerprint_seed: Option<FingerprintSeed>,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub extension_paths: Vec<PathBuf>,
    /// Each entry needs a corresponding verified backend capability. Unknown
    /// fingerprint switches remain requirements, never presumed successful.
    pub engine_requirements: Vec<String>,
}

impl LaunchOptions {
    /// Determine whether persistent identity storage is needed, before acquiring
    /// or reading a seed file. Explicit/off raw switches leave stored seeds alone.
    pub fn needs_persistent_seed(&self) -> bool {
        self.stealth_args
            && self.fingerprint_seed.is_none()
            && !self.args.iter().any(|arg| flag_key(arg) == "--fingerprint")
    }

    /// Pure preparation: GeoIP network activity is injected by a caller. The
    /// result contains no proxy credentials in argv and launches no subprocess.
    pub fn prepare(
        &self,
        persisted_seed: Option<FingerprintSeed>,
        geo: Option<&GeoLocation>,
    ) -> Result<PreparedLaunch, ConfigError> {
        self.context.validate()?;
        let proxy = self
            .proxy
            .as_ref()
            .map(ProxyConfig::normalized)
            .transpose()?;
        let raw_seed = self
            .args
            .iter()
            .rev()
            .find(|arg| flag_key(arg) == "--fingerprint");
        let fingerprint_seed = if let Some(raw) = raw_seed {
            let value = raw.split_once('=').ok_or(ConfigError::Seed)?.1;
            if ["off", "false", "0", "disable", "disabled"].contains(&value) {
                None
            } else {
                Some(FingerprintSeed::new(
                    value.parse().map_err(|_| ConfigError::Seed)?,
                )?)
            }
        } else if self.stealth_args || self.fingerprint_seed.is_some() {
            Some(match self.fingerprint_seed.or(persisted_seed) {
                Some(seed) => seed,
                None => FingerprintSeed::random()?,
            })
        } else {
            None
        };

        let mut flags: Vec<(String, String)> = Vec::new();
        if !self.sandbox {
            put_flag(&mut flags, "--no-sandbox".to_owned());
        }
        if self.stealth_args {
            if let Some(seed) = fingerprint_seed {
                put_flag(&mut flags, format!("--fingerprint={seed}"));
                put_flag(
                    &mut flags,
                    format!(
                        "--fingerprint-platform={}",
                        if cfg!(target_os = "macos") {
                            "macos"
                        } else {
                            "windows"
                        }
                    ),
                );
            }
        } else if let Some(seed) = self.fingerprint_seed {
            put_flag(&mut flags, format!("--fingerprint={seed}"));
        }
        if !self.headless || cfg!(target_os = "windows") {
            put_flag(&mut flags, "--ignore-gpu-blocklist".to_owned());
        }
        for arg in &self.args {
            validate_argument(arg)?;
            put_flag(&mut flags, arg.clone());
        }

        let mut timezone = self
            .timezone
            .clone()
            .or_else(|| self.timezone_id.clone())
            .or_else(|| flag_value(&flags, "--fingerprint-timezone").map(str::to_owned));
        let mut locale = self.locale.clone().or_else(|| {
            flag_value(&flags, "--lang")
                .or_else(|| flag_value(&flags, "--fingerprint-locale"))
                .map(str::to_owned)
        });
        if self.geoip {
            timezone = timezone.or_else(|| geo.and_then(|g| g.timezone.clone()));
            locale = locale.or_else(|| geo.and_then(|g| g.locale.clone()));
            if timezone.is_none() {
                return Err(ConfigError::GeoIp("timezone"));
            }
            if locale.is_none() {
                return Err(ConfigError::GeoIp("locale"));
            }
        }
        if let Some(timezone) = &timezone {
            timezone
                .parse::<chrono_tz::Tz>()
                .map_err(|_| ConfigError::Option("timezone must be a known IANA identifier"))?;
            put_flag(&mut flags, format!("--fingerprint-timezone={timezone}"));
        }
        if let Some(locale) = &locale {
            validate_locale(locale)?;
            put_flag(&mut flags, format!("--lang={locale}"));
            put_flag(&mut flags, format!("--fingerprint-locale={locale}"));
        }

        match flag_value(&flags, "--fingerprint-webrtc-ip") {
            Some("auto") => {
                if proxy.is_none() {
                    return Err(ConfigError::Option("automatic WebRTC IP requires a proxy"));
                }
                let ip = geo
                    .and_then(|g| g.exit_ip)
                    .ok_or(ConfigError::GeoIp("proxy exit IP"))?;
                put_flag(&mut flags, format!("--fingerprint-webrtc-ip={ip}"));
            }
            Some(ip) => {
                ip.parse::<IpAddr>()
                    .map_err(|_| ConfigError::Option("WebRTC IP must be an IP address or auto"))?;
            }
            None => {
                if self.geoip
                    && let Some(ip) = geo.and_then(|g| g.exit_ip)
                {
                    put_flag(&mut flags, format!("--fingerprint-webrtc-ip={ip}"));
                }
            }
        }

        let mut extension_paths = Vec::with_capacity(self.extension_paths.len());
        for path in &self.extension_paths {
            let canonical = validate_extension(path)?;
            if !extension_paths.contains(&canonical) {
                extension_paths.push(canonical);
            }
        }
        if !extension_paths.is_empty() {
            let joined = extension_paths
                .iter()
                .map(|path| path.to_str().expect("validated UTF-8"))
                .collect::<Vec<_>>()
                .join(",");
            put_flag(&mut flags, format!("--load-extension={joined}"));
            put_flag(&mut flags, format!("--disable-extensions-except={joined}"));
        }
        if self.start_maximized
            && !flags.iter().any(|(key, _)| {
                ["--start-maximized", "--window-size", "--window-position"].contains(&key.as_str())
            })
        {
            put_flag(&mut flags, "--start-maximized".to_owned());
        }
        let mut context = self.context.clone();
        if context.no_viewport {
            context.viewport = None;
        }
        if context.viewport.is_none() {
            context.no_viewport = true;
        }
        let mut engine_requirements: Vec<String> = flags
            .iter()
            .filter(|(key, _)| key == "--fingerprint" || key.starts_with("--fingerprint-"))
            .map(|(key, _)| key.trim_start_matches("--").to_owned())
            .collect();
        if !extension_paths.is_empty() {
            engine_requirements.push("chrome-extensions".to_owned());
        }
        if proxy.as_ref().is_some_and(ProxyConfig::has_credentials) {
            engine_requirements.push("authenticated-proxy".to_owned());
        }
        Ok(PreparedLaunch {
            headless: self.headless,
            args: flags.into_iter().map(|(_, value)| value).collect(),
            context,
            proxy,
            fingerprint_seed,
            timezone,
            locale,
            extension_paths,
            engine_requirements,
        })
    }
}

fn flag_key(arg: &str) -> &str {
    arg.split_once('=').map_or(arg, |(key, _)| key)
}

fn put_flag(flags: &mut Vec<(String, String)>, value: String) {
    let key = flag_key(&value).to_owned();
    if let Some((_, old)) = flags.iter_mut().find(|(old, _)| old == &key) {
        *old = value;
    } else {
        flags.push((key, value));
    }
}

fn flag_value<'a>(flags: &'a [(String, String)], key: &str) -> Option<&'a str> {
    flags
        .iter()
        .find(|(existing, _)| existing == key)
        .and_then(|(_, value)| value.split_once('=').map(|(_, value)| value))
}

fn validate_argument(arg: &str) -> Result<(), ConfigError> {
    let key = flag_key(arg);
    if !key.starts_with("--")
        || key.len() <= 2
        || key.bytes().any(|byte| byte.is_ascii_whitespace())
        || arg.chars().any(char::is_control)
    {
        return Err(ConfigError::Option(
            "arguments must be --flag or --flag=value without control characters",
        ));
    }
    if [
        "--user-data-dir",
        "--profile-directory",
        "--remote-debugging-port",
        "--remote-debugging-address",
        "--remote-debugging-pipe",
        "--proxy-server",
        "--proxy-bypass-list",
    ]
    .contains(&key)
    {
        return Err(ConfigError::ManagedArgument(key.to_owned()));
    }
    Ok(())
}

pub fn validate_locale(locale: &str) -> Result<(), ConfigError> {
    if locale.is_empty() || locale.len() > 256 {
        return Err(ConfigError::Option(
            "locale must be a BCP-47 language tag or comma-separated language list",
        ));
    }
    for tag in locale.split(',') {
        let mut components = tag.split('-');
        let language = components.next().unwrap_or_default();
        if language.is_empty()
            || language.len() > 8
            || !language.bytes().all(|b| b.is_ascii_alphabetic())
            || components.any(|part| {
                part.is_empty()
                    || part.len() > 8
                    || !part.bytes().all(|b| b.is_ascii_alphanumeric())
            })
        {
            return Err(ConfigError::Option(
                "locale must be a BCP-47 language tag or comma-separated language list",
            ));
        }
    }
    Ok(())
}

fn validate_extension(path: &std::path::Path) -> Result<PathBuf, ConfigError> {
    let canonical = path.canonicalize()?;
    if !canonical.is_dir() {
        return Err(ConfigError::Extension(
            "expected an unpacked extension directory",
        ));
    }
    let path_text = canonical.to_str().ok_or(ConfigError::Extension(
        "extension paths must be valid UTF-8",
    ))?;
    if path_text.contains(',') || path_text.chars().any(char::is_control) {
        return Err(ConfigError::Extension(
            "path cannot contain commas or control characters",
        ));
    }
    let manifest_path = canonical.join("manifest.json");
    let metadata = std::fs::symlink_metadata(&manifest_path)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > 16 * 1024 * 1024
    {
        return Err(ConfigError::Extension(
            "manifest must be a regular file no larger than 16 MiB",
        ));
    }
    let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(manifest_path)?)
        .map_err(|_| ConfigError::Extension("manifest is not valid JSON"))?;
    if !matches!(
        manifest
            .get("manifest_version")
            .and_then(serde_json::Value::as_u64),
        Some(2 | 3)
    ) || manifest
        .get("name")
        .and_then(serde_json::Value::as_str)
        .is_none_or(str::is_empty)
        || manifest
            .get("version")
            .and_then(serde_json::Value::as_str)
            .is_none_or(str::is_empty)
    {
        return Err(ConfigError::Extension(
            "manifest requires version 2 or 3, name and version",
        ));
    }
    Ok(canonical)
}
