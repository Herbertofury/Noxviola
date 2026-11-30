//! Compatibility with a caller-provided Cloak Chromium executable.
//!
//! Entitlement remains the executable/vendor's decision. This module forwards
//! normal configuration and observes denial signals; it supplies no engine or
//! CDM bytes and never grants or bypasses a license.

use crate::config::{ConfigError, EngineOptions, ProxyConfig};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};
use thiserror::Error;

pub const LICENSE_KEY_ENV: &str = "CLOAKBROWSER_LICENSE_KEY";
pub const LICENSE_STATUS_FILE_ENV: &str = "CLOAKBROWSER_LICENSE_STATUS_FILE";
const WIDEVINE_HINT: &str = "latest-component-updated-widevine-cdm";

/// The selected Cloak executable implements native authenticated HTTP(S),
/// SOCKS5 UDP ASSOCIATE and transparent proxying. Its documented argument is
/// the transport boundary: never include this result in plans, logs or receipts.
pub(crate) fn native_proxy_argument(proxy: &ProxyConfig) -> Result<String, ConfigError> {
    let proxy = proxy.normalized()?;
    let encode = |value: &str| {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let mut encoded = String::new();
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                encoded.push(char::from(byte));
            } else {
                encoded.push('%');
                encoded.push(char::from(HEX[usize::from(byte >> 4)]));
                encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
            }
        }
        encoded
    };
    let user = proxy.username.as_deref().map(encode).unwrap_or_default();
    let userinfo = match proxy.password.as_deref() {
        Some(password) => format!("{user}:{}@", encode(password)),
        None if !user.is_empty() => format!("{user}@"),
        None => String::new(),
    };
    let (scheme, authority) = proxy
        .server
        .split_once("://")
        .ok_or(ConfigError::Proxy("malformed endpoint"))?;
    Ok(format!("--proxy-server={scheme}://{userinfo}{authority}"))
}

#[derive(Clone, Copy, Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LicenseDenial {
    #[error(
        "CloakBrowser license session limit reached; close another licensed session or check your plan"
    )]
    SessionLimit,
    #[error(
        "CloakBrowser license key is missing, invalid, or expired; check CLOAKBROWSER_LICENSE_KEY or the saved key"
    )]
    InvalidOrMissingKey,
    #[error(
        "CloakBrowser could not verify the license because its license service or connection is unavailable"
    )]
    VerificationUnavailable,
    #[error(
        "CloakBrowser license configuration is invalid; check cache permissions and --license-route (auto, direct, or proxy with a configured proxy)"
    )]
    LocalConfiguration,
}

impl LicenseDenial {
    pub const fn from_exit_code(code: i32) -> Option<Self> {
        match code {
            76 => Some(Self::SessionLimit),
            77 => Some(Self::InvalidOrMissingKey),
            78 => Some(Self::VerificationUnavailable),
            79 => Some(Self::LocalConfiguration),
            _ => None,
        }
    }
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::SessionLimit => 76,
            Self::InvalidOrMissingKey => 77,
            Self::VerificationUnavailable => 78,
            Self::LocalConfiguration => 79,
        }
    }
}

struct GuardInner {
    path: PathBuf,
    _directory: tempfile::TempDir,
    observed: AtomicU8,
}

/// Per-launch bounded, on-demand denial observation. Clones retain both the
/// private path and the first recognized denial after the engine file is removed.
#[derive(Clone)]
pub struct LicenseGuard(Arc<GuardInner>);

impl fmt::Debug for LicenseGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LicenseGuard")
            .field("observed", &self.0.observed.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl LicenseGuard {
    pub fn create(runtime_root: &Path) -> io::Result<Self> {
        if runtime_root
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(io::Error::other(
                "license status directory contains parent traversal",
            ));
        }
        let metadata = fs::symlink_metadata(runtime_root)?;
        #[cfg(windows)]
        let is_link = {
            use std::os::windows::fs::MetadataExt;
            metadata.file_type().is_symlink() || metadata.file_attributes() & 0x400 != 0
        };
        #[cfg(not(windows))]
        let is_link = metadata.file_type().is_symlink();
        if !metadata.is_dir() || is_link {
            return Err(io::Error::other(
                "license status root is not a real directory",
            ));
        }
        // The platform's temporary directory can have an aliased ancestor
        // (macOS /var -> /private/var). Resolve that caller-selected parent
        // before creating anything, then keep only the canonical private path
        // for the guard's entire lifetime, including TempDir cleanup.
        let runtime_root = fs::canonicalize(runtime_root)?;
        crate::artifact::reject_symlink_ancestors(&runtime_root)
            .map_err(|_| io::Error::other("license status directory contains a link"))?;
        let directory = tempfile::Builder::new()
            .prefix("license-")
            .tempdir_in(&runtime_root)?;
        Ok(Self(Arc::new(GuardInner {
            path: directory.path().join("denial.json"),
            _directory: directory,
            observed: AtomicU8::new(0),
        })))
    }

    /// Supply as CLOAKBROWSER_LICENSE_STATUS_FILE. The engine creates the file.
    pub fn status_file(&self) -> &Path {
        &self.0.path
    }

    pub fn denial(&self) -> Option<LicenseDenial> {
        if let Some(denial) =
            LicenseDenial::from_exit_code(self.0.observed.load(Ordering::Acquire).into())
        {
            return Some(denial);
        }
        let metadata = fs::symlink_metadata(&self.0.path).ok()?;
        if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > 64 {
            return None;
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let mut text = String::new();
        options
            .open(&self.0.path)
            .ok()?
            .take(65)
            .read_to_string(&mut text)
            .ok()?;
        if text.len() > 64 {
            return None;
        }
        let denial = LicenseDenial::from_exit_code(serde_json::from_str::<i32>(&text).ok()?)?;
        let _ = self.0.observed.compare_exchange(
            0,
            denial.exit_code() as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let _ = fs::remove_file(&self.0.path);
        LicenseDenial::from_exit_code(self.0.observed.load(Ordering::Acquire).into())
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LicenseSource {
    Parameter,
    Environment,
    CustomEnvironment,
    ExplicitFile,
    DefaultFile,
    CustomCacheFile,
    None,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WidevineStatus {
    Available,
    Seeded,
    Unchanged,
    NotInstalled,
    InvalidConfiguredDirectory,
    Disabled,
    UnsupportedPlatform,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WidevineReceipt {
    pub status: WidevineStatus,
    pub cdm_directory: Option<PathBuf>,
    /// Discovery is not evidence of successful DRM playback or entitlement.
    pub playback_verified: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EngineReceipt {
    pub license_source: LicenseSource,
    pub license_present: bool,
    pub license_status_tracking: bool,
    pub license_validation_performed: bool,
    pub environment_replaced: bool,
    pub widevine: WidevineReceipt,
}

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("engine option is invalid: {0}")]
    Invalid(&'static str),
    #[error("license key file exceeds the supported 16 KiB configuration limit")]
    KeyFileTooLarge,
    #[error("explicit license key file could not be read: {0}")]
    KeyFile(io::Error),
    #[error("engine compatibility setup failed: {0}")]
    Io(#[from] io::Error),
}

struct ResolvedLicense {
    key: Option<String>,
    source: LicenseSource,
}

pub(crate) struct PreparedEngine {
    replacement_environment: Option<BTreeMap<String, String>>,
    injected_key: Option<String>,
    pub guard: Option<LicenseGuard>,
    pub receipt: EngineReceipt,
}

impl PreparedEngine {
    pub(crate) fn apply(&self, command: &mut tokio::process::Command) {
        if let Some(environment) = &self.replacement_environment {
            command.env_clear().envs(environment);
        }
        if let Some(key) = &self.injected_key {
            command.env(LICENSE_KEY_ENV, key);
        }
        if let Some(guard) = &self.guard {
            command.env(LICENSE_STATUS_FILE_ENV, guard.status_file());
        }
    }
}

fn home_directory() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

fn cache_directory(options: &EngineOptions) -> Option<PathBuf> {
    options
        .cache_dir
        .clone()
        .or_else(|| {
            std::env::var_os("CLOAKBROWSER_CACHE_DIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| home_directory().map(|home| home.join(".cloakbrowser")))
}

fn nonempty_key(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn read_key_file(path: &Path) -> Result<Option<String>, EngineError> {
    if !fs::metadata(path).map_err(EngineError::KeyFile)?.is_file() {
        return Err(EngineError::Invalid(
            "license key path must be a regular file",
        ));
    }
    let file = fs::File::open(path).map_err(EngineError::KeyFile)?;
    if file.metadata().map_err(EngineError::KeyFile)?.len() > 16 * 1024 {
        return Err(EngineError::KeyFileTooLarge);
    }
    let mut key = String::new();
    file.take(16 * 1024 + 1)
        .read_to_string(&mut key)
        .map_err(EngineError::KeyFile)?;
    if key.len() > 16 * 1024 {
        return Err(EngineError::KeyFileTooLarge);
    }
    Ok(nonempty_key(Some(&key)))
}

fn resolve_license(options: &EngineOptions) -> Result<ResolvedLicense, EngineError> {
    let environment = std::env::var(LICENSE_KEY_ENV).ok();
    let (key, source) = if let Some(key) = nonempty_key(options.license_key.as_deref()) {
        (Some(key), LicenseSource::Parameter)
    } else if let Some(key) = nonempty_key(environment.as_deref()) {
        (Some(key), LicenseSource::Environment)
    } else if let Some(path) = &options.license_key_file {
        (read_key_file(path)?, LicenseSource::ExplicitFile)
    } else if let Some(cache) = cache_directory(options) {
        let key = match read_key_file(&cache.join("license.key")) {
            Ok(key) => key,
            Err(EngineError::KeyFile(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        let canonical = |path: PathBuf| fs::canonicalize(&path).unwrap_or(path);
        let default_cache = home_directory().map(|home| canonical(home.join(".cloakbrowser")));
        let source = if default_cache == Some(canonical(cache)) {
            LicenseSource::DefaultFile
        } else {
            LicenseSource::CustomCacheFile
        };
        (key, source)
    } else {
        (None, LicenseSource::None)
    };
    let (key, source) = if key.is_none() {
        let custom = options
            .env
            .as_ref()
            .and_then(|env| env.get(LICENSE_KEY_ENV))
            .and_then(|value| value.as_deref());
        match nonempty_key(custom) {
            Some(key) => (Some(key), LicenseSource::CustomEnvironment),
            None => (None, LicenseSource::None),
        }
    } else {
        (key, source)
    };
    if key.as_deref().is_some_and(|key| key.contains('\0')) {
        return Err(EngineError::Invalid("license key contains a NUL byte"));
    }
    Ok(ResolvedLicense { key, source })
}

fn widevine_receipt(status: WidevineStatus, cdm_directory: Option<PathBuf>) -> WidevineReceipt {
    WidevineReceipt {
        status,
        cdm_directory,
        playback_verified: false,
    }
}

/// Locate only an already-provided CDM. Explicit paths are exclusive.
pub fn inspect_widevine(options: &EngineOptions, executable: &Path) -> WidevineReceipt {
    if !cfg!(target_os = "linux") {
        return widevine_receipt(WidevineStatus::UnsupportedPlatform, None);
    }
    let disabled = options.widevine == Some(false)
        || (options.widevine.is_none()
            && std::env::var("CLOAKBROWSER_WIDEVINE").is_ok_and(|value| {
                ["0", "false", "off", "no"].contains(&value.trim().to_ascii_lowercase().as_str())
            }));
    if disabled {
        return widevine_receipt(WidevineStatus::Disabled, None);
    }
    let configured = options
        .widevine_cdm
        .clone()
        .or_else(|| std::env::var_os("CLOAKBROWSER_WIDEVINE_CDM").map(PathBuf::from));
    let resolve = |path: PathBuf| {
        (!path.as_os_str().is_empty()
            && !path.to_str().is_some_and(|path| path.trim().is_empty())
            && path.join("manifest.json").is_file())
        .then(|| fs::canonicalize(path).ok())
        .flatten()
    };
    if let Some(path) = configured {
        return match resolve(path) {
            Some(path) => widevine_receipt(WidevineStatus::Available, Some(path)),
            None => widevine_receipt(WidevineStatus::InvalidConfiguredDirectory, None),
        };
    }
    let mut candidates = Vec::new();
    if let Some(parent) = executable.parent() {
        candidates.push(parent.join("WidevineCdm"));
    }
    if let Some(cache) = cache_directory(options) {
        candidates.push(cache.join("WidevineCdm"));
    }
    for candidate in candidates {
        if let Some(path) = resolve(candidate) {
            return widevine_receipt(WidevineStatus::Available, Some(path));
        }
    }
    widevine_receipt(WidevineStatus::NotInstalled, None)
}

fn seed_widevine(options: &EngineOptions, executable: &Path, profile: &Path) -> WidevineReceipt {
    let mut receipt = inspect_widevine(options, executable);
    let Some(cdm) = &receipt.cdm_directory else {
        return receipt;
    };
    let result = (|| -> Result<bool, EngineError> {
        let directory = profile.join("WidevineCdm");
        let path = directory.join(WIDEVINE_HINT);
        crate::artifact::reject_symlink_ancestors(&path)
            .map_err(|_| EngineError::Invalid("Widevine hint path contains a link"))?;
        fs::create_dir_all(&directory)?;
        let cdm = cdm
            .to_str()
            .ok_or(EngineError::Invalid("Widevine directory must be UTF-8"))?;
        let content = serde_json::to_vec(&serde_json::json!({"Path": cdm}))
            .map_err(|_| EngineError::Invalid("Widevine directory cannot be serialized"))?;
        if let Ok(previous) = fs::File::open(&path)
            && previous.metadata()?.len() == content.len() as u64
        {
            let mut bytes = Vec::with_capacity(content.len());
            previous
                .take(content.len() as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes == content {
                return Ok(false);
            }
        }
        let mut file = tempfile::NamedTempFile::new_in(&directory)?;
        file.write_all(&content)?;
        file.as_file().sync_all()?;
        file.persist(&path).map_err(|error| error.error)?;
        Ok(true)
    })();
    receipt.status = match result {
        Ok(true) => WidevineStatus::Seeded,
        Ok(false) => WidevineStatus::Unchanged,
        Err(_) => WidevineStatus::Failed,
    };
    receipt
}

/// Read-only local diagnostics: no engine launch, vendor validation or DRM test.
pub fn inspect(
    options: &EngineOptions,
    executable: &Path,
    cloak: bool,
) -> Result<EngineReceipt, EngineError> {
    let license = if cloak {
        resolve_license(options)?
    } else {
        ResolvedLicense {
            key: None,
            source: LicenseSource::None,
        }
    };
    Ok(EngineReceipt {
        license_source: license.source,
        license_present: license.key.is_some(),
        license_status_tracking: false,
        license_validation_performed: false,
        environment_replaced: options.env.is_some(),
        widevine: inspect_widevine(options, executable),
    })
}

pub(crate) fn prepare(
    options: &EngineOptions,
    executable: &Path,
    profile: &Path,
    runtime_root: &Path,
    cloak: bool,
) -> Result<PreparedEngine, EngineError> {
    let license = if cloak {
        resolve_license(options)?
    } else {
        if options.license_key.is_some() || options.license_key_file.is_some() {
            return Err(EngineError::Invalid(
                "license options require the Cloak Chromium backend",
            ));
        }
        ResolvedLicense {
            key: None,
            source: LicenseSource::None,
        }
    };
    let replacement_environment = options.env.as_ref().map(|environment| {
        environment
            .iter()
            .filter_map(|(key, value)| value.as_ref().map(|value| (key.clone(), value.clone())))
            .collect()
    });
    let injected_key = if replacement_environment.is_some()
        || !matches!(
            license.source,
            LicenseSource::Environment | LicenseSource::DefaultFile | LicenseSource::None
        ) {
        license.key.clone()
    } else {
        None
    };
    let guard = cloak
        .then(|| LicenseGuard::create(runtime_root))
        .transpose()?;
    let widevine = if cloak || options.widevine == Some(true) || options.widevine_cdm.is_some() {
        seed_widevine(options, executable, profile)
    } else {
        widevine_receipt(WidevineStatus::Disabled, None)
    };
    let receipt = EngineReceipt {
        license_source: license.source,
        license_present: license.key.is_some(),
        license_status_tracking: guard.is_some(),
        license_validation_performed: false,
        environment_replaced: options.env.is_some(),
        widevine,
    };
    Ok(PreparedEngine {
        replacement_environment,
        injected_key,
        guard,
        receipt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn root() -> tempfile::TempDir {
        tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn license_status_resolves_parent_aliases_but_rejects_a_linked_root() {
        let root = root();
        let actual = root.path().join("actual");
        let selected = actual.join("runtime");
        fs::create_dir_all(&selected).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        let guard = LicenseGuard::create(&alias.join("runtime")).unwrap();
        assert!(guard.status_file().starts_with(&selected));
        fs::write(guard.status_file(), "77").unwrap();
        assert_eq!(guard.denial(), Some(LicenseDenial::InvalidOrMissingKey));
        drop(guard);
        assert_eq!(fs::read_dir(&selected).unwrap().count(), 0);
        assert!(LicenseGuard::create(&alias).is_err());
        assert!(LicenseGuard::create(&selected.join("..")).is_err());
        assert!(selected.is_dir());
    }

    #[test]
    fn license_status_accepts_the_platform_temporary_directory() {
        let root = tempfile::tempdir().unwrap();
        let guard = LicenseGuard::create(root.path()).unwrap();
        assert!(
            guard
                .status_file()
                .starts_with(root.path().canonicalize().unwrap())
        );
        fs::write(guard.status_file(), "76").unwrap();
        assert_eq!(guard.denial(), Some(LicenseDenial::SessionLimit));
    }

    #[test]
    fn vendor_denial_codes_are_specific_and_cached_after_consumption() {
        let root = root();
        for code in 76..=79 {
            let guard = LicenseGuard::create(root.path()).unwrap();
            assert!(guard.denial().is_none());
            fs::write(guard.status_file(), code.to_string()).unwrap();
            assert_eq!(guard.denial().unwrap().exit_code(), code);
            assert!(!guard.status_file().exists());
            assert_eq!(guard.clone().denial().unwrap().exit_code(), code);
        }
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn partial_unknown_and_oversized_status_never_become_a_license_denial() {
        let root = root();
        let guard = LicenseGuard::create(root.path()).unwrap();
        for value in ["7", "99", "\"77\"", "{\"code\":77}", "true"] {
            fs::write(guard.status_file(), value).unwrap();
            assert!(guard.denial().is_none());
        }
        fs::write(guard.status_file(), " ".repeat(65) + "77").unwrap();
        assert!(guard.denial().is_none());
        fs::write(guard.status_file(), "77\n").unwrap();
        assert_eq!(guard.denial(), Some(LicenseDenial::InvalidOrMissingKey));
    }

    #[cfg(unix)]
    #[test]
    fn denial_guard_does_not_follow_a_replaced_status_symlink() {
        let root = root();
        let guard = LicenseGuard::create(root.path()).unwrap();
        let unrelated = root.path().join("unrelated");
        fs::write(&unrelated, "76").unwrap();
        std::os::unix::fs::symlink(&unrelated, guard.status_file()).unwrap();
        assert!(guard.denial().is_none());
        assert_eq!(fs::read_to_string(unrelated).unwrap(), "76");
    }

    #[test]
    fn engine_receipts_and_debug_never_serialize_the_supplied_key() {
        let root = root();
        let profile = root.path().join("profile");
        fs::create_dir(&profile).unwrap();
        let options = EngineOptions {
            license_key: Some("cb_fixture_never_print_this_key".into()),
            widevine: Some(false),
            ..Default::default()
        };
        let engine = prepare(&options, Path::new("unused"), &profile, root.path(), true).unwrap();
        assert_eq!(engine.receipt.license_source, LicenseSource::Parameter);
        assert!(engine.receipt.license_present && engine.receipt.license_status_tracking);
        assert!(!engine.receipt.license_validation_performed);
        assert!(
            !serde_json::to_string(&engine.receipt)
                .unwrap()
                .contains("cb_fixture")
        );
        assert!(!format!("{:?}", engine.guard).contains("cb_fixture"));
    }

    #[test]
    fn native_proxy_argument_encodes_credentials_without_losing_empty_passwords() {
        for (source, expected) in [
            (
                "socks5://u%3Dser:p%40ss%3D@proxy.invalid:1080",
                "--proxy-server=socks5://u%3Dser:p%40ss%3D@proxy.invalid:1080",
            ),
            (
                "https://u%20s:p%2Fa@[2001:db8::1]:8443",
                "--proxy-server=https://u%20s:p%2Fa@[2001:db8::1]:8443",
            ),
            (
                "socks5h://user:@proxy.invalid:1080",
                "--proxy-server=socks5h://user:@proxy.invalid:1080",
            ),
            (
                "http://:password@proxy.invalid:8080",
                "--proxy-server=http://:password@proxy.invalid:8080",
            ),
            (
                "http://user@proxy.invalid:8080",
                "--proxy-server=http://user@proxy.invalid:8080",
            ),
            (
                "proxy.invalid:8080",
                "--proxy-server=http://proxy.invalid:8080",
            ),
        ] {
            assert_eq!(
                native_proxy_argument(&ProxyConfig::parse(source).unwrap()).unwrap(),
                expected
            );
        }
        let proxy = ProxyConfig::from_parts(
            "socks5://proxy.invalid:1080",
            Some("ü=~".into()),
            Some("é /@".into()),
            "",
        )
        .unwrap();
        assert_eq!(
            native_proxy_argument(&proxy).unwrap(),
            "--proxy-server=socks5://%C3%BC%3D~:%C3%A9%20%2F%40@proxy.invalid:1080"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn already_supplied_widevine_is_seeded_atomically_and_unchanged_on_reopen() {
        let root = root();
        let cdm = root.path().join("CDM-é");
        let profile = root.path().join("profile");
        fs::create_dir(&cdm).unwrap();
        fs::create_dir(&profile).unwrap();
        fs::write(cdm.join("manifest.json"), "{\"version\":\"fixture\"}").unwrap();
        let options = EngineOptions {
            widevine: Some(true),
            widevine_cdm: Some(cdm.clone()),
            ..Default::default()
        };
        let receipt = seed_widevine(&options, Path::new("unused"), &profile);
        assert_eq!(receipt.status, WidevineStatus::Seeded);
        assert!(!receipt.playback_verified);
        let hint = profile.join("WidevineCdm").join(WIDEVINE_HINT);
        let before = fs::metadata(&hint).unwrap().modified().unwrap();
        let content: serde_json::Value = serde_json::from_slice(&fs::read(&hint).unwrap()).unwrap();
        assert_eq!(
            content["Path"],
            serde_json::to_value(cdm.canonicalize().unwrap()).unwrap()
        );
        assert_eq!(
            seed_widevine(&options, Path::new("unused"), &profile).status,
            WidevineStatus::Unchanged
        );
        assert_eq!(fs::metadata(&hint).unwrap().modified().unwrap(), before);
        assert_eq!(fs::read_dir(&cdm).unwrap().count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_invalid_explicit_cdm_never_falls_back_to_another_installation() {
        let root = root();
        let adjacent = root.path().join("WidevineCdm");
        fs::create_dir(&adjacent).unwrap();
        fs::write(adjacent.join("manifest.json"), "{}").unwrap();
        let options = EngineOptions {
            widevine: Some(true),
            widevine_cdm: Some(root.path().join("missing-cdm")),
            ..Default::default()
        };
        let receipt = inspect_widevine(&options, &root.path().join("chrome"));
        assert_eq!(receipt.status, WidevineStatus::InvalidConfiguredDirectory);
        assert!(receipt.cdm_directory.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn widevine_hint_symlinks_do_not_modify_an_unrelated_directory() {
        let root = root();
        let cdm = root.path().join("cdm");
        let profile = root.path().join("profile");
        let unrelated = root.path().join("unrelated");
        for path in [&cdm, &profile, &unrelated] {
            fs::create_dir(path).unwrap();
        }
        fs::write(cdm.join("manifest.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&unrelated, profile.join("WidevineCdm")).unwrap();
        let options = EngineOptions {
            widevine: Some(true),
            widevine_cdm: Some(cdm),
            ..Default::default()
        };
        assert_eq!(
            seed_widevine(&options, Path::new("unused"), &profile).status,
            WidevineStatus::Failed
        );
        assert_eq!(fs::read_dir(unrelated).unwrap().count(), 0);
    }
}
