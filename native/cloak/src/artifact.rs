//! Signed, version-bound installation of complete browser engine distributions.
//!
//! A caller-pinned signing key authenticates every file and directory. A private,
//! verified archive snapshot is the only extraction input; the external archive
//! path is never reopened after verification.

use base64::Engine;
use ed25519_dalek::{Signature, VerifyingKey};
use flate2::read::MultiGzDecoder;
use fs2::FileExt;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    time::Duration,
};
use thiserror::Error;

const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
const RECEIPTS: [&str; 2] = ["release.json", "release.sig"];

#[derive(Debug, Error)]
pub enum ArtifactError {
    #[error("release manifest is invalid: {0}")]
    InvalidManifest(String),
    #[error("release signature is invalid or no trusted key matched")]
    Signature,
    #[error("signed version does not match requested version or platform")]
    VersionMismatch,
    #[error("artifact content does not match its signed digest")]
    HashMismatch,
    #[error("archive or installation contains an unsafe, duplicate, missing or undeclared entry")]
    UnsafeArchive,
    #[error("artifact exceeds its configured byte/file budget")]
    Budget,
    #[error("a different, changed or incomplete installation already exists; it was preserved")]
    ExistingInstallation,
    #[error("another installer is operating on this release")]
    Busy,
    #[error("download failed: {0}")]
    Download(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveFormat {
    TarGz,
    Zip,
    File,
}

/// All parent directories must be declared. ZIP files may omit directory records;
/// their directories are still created from this authenticated complete list.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ManifestEntry {
    Directory,
    File {
        sha256: String,
        size: u64,
        executable: bool,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    pub schema_version: u32,
    pub version: String,
    pub platform: String,
    pub archive_url: String,
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub archive_format: ArchiveFormat,
    pub executable: String,
    pub executable_sha256: String,
    /// Explicit upper bounds checked against the signed complete entry list.
    pub unpacked_bytes: u64,
    /// Counts files and directories, excluding the two verification receipts.
    pub file_count: u64,
    pub entries: BTreeMap<String, ManifestEntry>,
}

#[derive(Clone, Debug, Serialize)]
pub struct InstalledArtifact {
    pub version: String,
    pub directory: PathBuf,
    pub executable: PathBuf,
    pub archive_sha256: String,
    pub executable_sha256: String,
    pub verified_entries: usize,
}

/// Private fields prevent unsigned deserialized manifests reaching installation.
#[derive(Clone, Debug)]
pub struct VerifiedManifest {
    manifest: ReleaseManifest,
    raw: Vec<u8>,
    signature: String,
}

impl VerifiedManifest {
    pub fn verify(
        raw: &[u8],
        signature_base64: &str,
        trusted_keys: &[[u8; 32]],
        requested_version: &str,
        requested_platform: &str,
    ) -> Result<Self, ArtifactError> {
        if raw.len() > MAX_MANIFEST_BYTES {
            return Err(ArtifactError::Budget);
        }
        let signature_bytes = base64::engine::general_purpose::STANDARD
            .decode(signature_base64.trim())
            .map_err(|_| ArtifactError::Signature)?;
        let signature =
            Signature::from_slice(&signature_bytes).map_err(|_| ArtifactError::Signature)?;
        if !trusted_keys.iter().any(|key| {
            VerifyingKey::from_bytes(key)
                .is_ok_and(|key| key.verify_strict(raw, &signature).is_ok())
        }) {
            return Err(ArtifactError::Signature);
        }
        let manifest: ReleaseManifest = serde_json::from_slice(raw)
            .map_err(|e| ArtifactError::InvalidManifest(e.to_string()))?;
        manifest.validate()?;
        if manifest.version != requested_version || manifest.platform != requested_platform {
            return Err(ArtifactError::VersionMismatch);
        }
        Ok(Self {
            manifest,
            raw: raw.to_vec(),
            signature: signature_base64.trim().to_string(),
        })
    }

    pub fn manifest(&self) -> &ReleaseManifest {
        &self.manifest
    }

    pub fn install_from_archive(
        &self,
        archive: &Path,
        cache_root: &Path,
    ) -> Result<InstalledArtifact, ArtifactError> {
        let mut source = open_read(archive, false)?;
        ensure_safe_directory(cache_root)?;
        let release_name = format!("{}-{}", self.manifest.version, self.manifest.platform);
        let lock = open_regular(&cache_root.join(format!(".{release_name}.lock")), false)?;
        lock.try_lock_exclusive().map_err(|e| {
            if e.kind() == io::ErrorKind::WouldBlock {
                ArtifactError::Busy
            } else {
                ArtifactError::Io(e)
            }
        })?;
        let destination = cache_root.join(&release_name);
        // Preserve any existing object, including dangling links and empty dirs.
        match fs::symlink_metadata(&destination) {
            Ok(_) => {
                return self
                    .verify_installation(&destination)
                    .map_err(|_| ArtifactError::ExistingInstallation);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let stage = tempfile::Builder::new()
            .prefix(".noxviola-install-")
            .tempdir_in(cache_root)?;
        let mut snapshot = open_regular(&stage.path().join("archive.snapshot"), true)?;
        copy_verified_snapshot(&mut source, &mut snapshot, &self.manifest)?;
        drop(source);
        let payload = stage.path().join("payload");
        ensure_safe_directory(&payload)?;
        self.extract(&mut snapshot, &payload)?;
        drop(snapshot);
        write_new(&payload.join(RECEIPTS[0]), &self.raw)?;
        write_new(&payload.join(RECEIPTS[1]), self.signature.as_bytes())?;
        self.verify_installation(&payload)?;
        sync_tree_directories(&payload, &self.manifest)?;
        publish_noreplace(&payload, &destination)?;
        sync_directory(cache_root)?;
        // Stage owns only the snapshot and unpublished payload; cleanup cannot
        // traverse into the release after the atomic move.
        self.verify_installation(&destination)
    }

    pub fn verify_installation(
        &self,
        directory: &Path,
    ) -> Result<InstalledArtifact, ArtifactError> {
        reject_symlink_ancestors(directory)?;
        let root = fs::symlink_metadata(directory)?;
        if !root.is_dir() || is_link(&root) {
            return Err(ArtifactError::UnsafeArchive);
        }
        if read_bounded_regular(&directory.join(RECEIPTS[0]), MAX_MANIFEST_BYTES)? != self.raw
            || read_bounded_regular(&directory.join(RECEIPTS[1]), 256)? != self.signature.as_bytes()
        {
            return Err(ArtifactError::ExistingInstallation);
        }
        let mut seen = BTreeSet::new();
        let mut stack = vec![PathBuf::new()];
        while let Some(relative_dir) = stack.pop() {
            for entry in fs::read_dir(directory.join(&relative_dir))? {
                let entry = entry?;
                let relative = relative_dir.join(entry.file_name());
                let name = portable_name(&relative)?;
                let metadata = fs::symlink_metadata(entry.path())?;
                if is_link(&metadata) {
                    return Err(ArtifactError::UnsafeArchive);
                }
                if RECEIPTS.contains(&name.as_str()) {
                    if !metadata.is_file() {
                        return Err(ArtifactError::UnsafeArchive);
                    }
                    continue;
                }
                let expected = self
                    .manifest
                    .entries
                    .get(&name)
                    .ok_or(ArtifactError::UnsafeArchive)?;
                if !seen.insert(name.clone()) {
                    return Err(ArtifactError::UnsafeArchive);
                }
                match expected {
                    ManifestEntry::Directory if metadata.is_dir() => stack.push(relative),
                    ManifestEntry::File {
                        sha256,
                        size,
                        executable,
                    } if metadata.is_file() => {
                        if metadata.len() != *size {
                            return Err(ArtifactError::HashMismatch);
                        }
                        let mut file = open_read(&entry.path(), true)?;
                        if digest_reader(&mut file, Some(*size))? != sha256.to_lowercase() {
                            return Err(ArtifactError::HashMismatch);
                        }
                        verify_path_identity(&file, &entry.path())?;
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            if (file.metadata()?.permissions().mode() & 0o111 != 0) != *executable {
                                return Err(ArtifactError::ExistingInstallation);
                            }
                        }
                        #[cfg(not(unix))]
                        let _ = executable;
                    }
                    _ => return Err(ArtifactError::UnsafeArchive),
                }
            }
        }
        if seen.len() != self.manifest.entries.len() {
            return Err(ArtifactError::UnsafeArchive);
        }
        Ok(InstalledArtifact {
            version: self.manifest.version.clone(),
            directory: directory.to_owned(),
            executable: directory.join(&self.manifest.executable),
            archive_sha256: self.manifest.archive_sha256.clone(),
            executable_sha256: self.manifest.executable_sha256.clone(),
            verified_entries: seen.len(),
        })
    }

    fn extract(&self, snapshot: &mut File, destination: &Path) -> Result<(), ArtifactError> {
        snapshot.seek(SeekFrom::Start(0))?;
        for (path, entry) in &self.manifest.entries {
            if matches!(entry, ManifestEntry::Directory) {
                ensure_safe_directory(&destination.join(path))?;
            }
        }
        let mut extraction = Extraction {
            manifest: &self.manifest,
            destination,
            seen: BTreeSet::new(),
            files: BTreeSet::new(),
        };
        match self.manifest.archive_format {
            ArchiveFormat::File => extraction.write(
                Path::new(&self.manifest.executable),
                self.manifest.archive_bytes,
                snapshot,
            )?,
            ArchiveFormat::TarGz => {
                let mut reader = tar::Archive::new(MultiGzDecoder::new(snapshot));
                reader.set_ignore_zeros(true);
                for entry in reader.entries()? {
                    let mut entry = entry?;
                    let kind = entry.header().entry_type();
                    let path = canonical_archive_path(&entry.path()?, kind.is_dir())?;
                    if kind.is_dir() {
                        extraction.directory(&path)?;
                    } else if kind.is_file() {
                        let size = entry.size();
                        extraction.write(&path, size, &mut entry)?;
                    } else {
                        return Err(ArtifactError::UnsafeArchive);
                    }
                }
                // Consume concatenated members and final CRC/footer validation.
                io::copy(&mut reader.into_inner(), &mut io::sink())?;
            }
            ArchiveFormat::Zip => {
                let mut reader = zip::ZipArchive::new(snapshot)
                    .map_err(|e| ArtifactError::InvalidManifest(e.to_string()))?;
                for index in 0..reader.len() {
                    let mut entry = reader
                        .by_index(index)
                        .map_err(|e| ArtifactError::InvalidManifest(e.to_string()))?;
                    let raw_name = std::str::from_utf8(entry.name_raw())
                        .map_err(|_| ArtifactError::UnsafeArchive)?;
                    let is_directory = entry.is_dir();
                    let path = canonical_archive_path(Path::new(raw_name), is_directory)?;
                    if entry.enclosed_name().is_none() {
                        return Err(ArtifactError::UnsafeArchive);
                    }
                    let kind = entry.unix_mode().unwrap_or(0o100644) & 0o170000;
                    if kind != 0 && kind != 0o100000 && kind != 0o040000 {
                        return Err(ArtifactError::UnsafeArchive);
                    }
                    if is_directory {
                        if entry.size() != 0 {
                            return Err(ArtifactError::UnsafeArchive);
                        }
                        extraction.directory(&path)?;
                    } else {
                        if kind == 0o040000 {
                            return Err(ArtifactError::UnsafeArchive);
                        }
                        let size = entry.size();
                        extraction.write(&path, size, &mut entry)?;
                    }
                }
            }
        }
        let expected_files = self
            .manifest
            .entries
            .values()
            .filter(|entry| matches!(entry, ManifestEntry::File { .. }))
            .count();
        if extraction.files.len() != expected_files {
            return Err(ArtifactError::UnsafeArchive);
        }
        Ok(())
    }
}

impl ReleaseManifest {
    fn validate(&self) -> Result<(), ArtifactError> {
        let invalid = |message: &str| ArtifactError::InvalidManifest(message.to_owned());
        let parts: Vec<_> = self.version.split('.').collect();
        if !(3..=5).contains(&parts.len())
            || parts.iter().any(|part| {
                part.is_empty()
                    || part.len() > 10
                    || !part.bytes().all(|byte| byte.is_ascii_digit())
            })
        {
            return Err(invalid("version must contain 3 to 5 numeric components"));
        }
        if self.schema_version != 1
            || self.platform.is_empty()
            || self.platform.len() > 80
            || !self
                .platform
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return Err(invalid("unsupported schema/platform"));
        }
        let url = url::Url::parse(&self.archive_url).map_err(|_| invalid("invalid archive URL"))?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid(
                "archive requires an HTTPS URL without credentials/fragment",
            ));
        }
        if !valid_hash(&self.archive_sha256) || !valid_hash(&self.executable_sha256) {
            return Err(invalid("invalid SHA-256 digest"));
        }
        safe_relative(Path::new(&self.executable))?;
        if self.archive_bytes == 0
            || self.unpacked_bytes == 0
            || self.file_count == 0
            || self.entries.is_empty()
        {
            return Err(invalid("artifact and entry budgets must be nonzero"));
        }
        if self.entries.len() as u64 > self.file_count {
            return Err(ArtifactError::Budget);
        }
        let mut footprint = 0u64;
        let mut files = 0usize;
        let mut portable_names = BTreeSet::new();
        for (path, entry) in &self.entries {
            safe_relative(Path::new(path))?;
            if RECEIPTS.contains(&path.as_str()) || !portable_names.insert(path.to_lowercase()) {
                return Err(ArtifactError::UnsafeArchive);
            }
            if let Some(parent) = Path::new(path)
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                && !matches!(
                    self.entries
                        .get(parent.to_str().ok_or(ArtifactError::UnsafeArchive)?),
                    Some(ManifestEntry::Directory)
                )
            {
                return Err(invalid(
                    "every parent directory must have a signed directory entry",
                ));
            }
            if let ManifestEntry::File { sha256, size, .. } = entry {
                if !valid_hash(sha256) {
                    return Err(invalid("invalid entry SHA-256 digest"));
                }
                footprint = footprint.checked_add(*size).ok_or(ArtifactError::Budget)?;
                files += 1;
            }
        }
        if footprint > self.unpacked_bytes {
            return Err(ArtifactError::Budget);
        }
        match self.entries.get(&self.executable) {
            Some(ManifestEntry::File {
                sha256,
                executable: true,
                ..
            }) if sha256.eq_ignore_ascii_case(&self.executable_sha256) => {}
            _ => {
                return Err(invalid(
                    "main executable must match an executable file entry and digest",
                ));
            }
        }
        if self.archive_format == ArchiveFormat::File && files != 1 {
            return Err(invalid("a raw-file archive contains exactly one file"));
        }
        Ok(())
    }
}

struct Extraction<'a> {
    manifest: &'a ReleaseManifest,
    destination: &'a Path,
    seen: BTreeSet<PathBuf>,
    files: BTreeSet<PathBuf>,
}
impl Extraction<'_> {
    fn directory(&mut self, path: &Path) -> Result<(), ArtifactError> {
        safe_relative(path)?;
        if !self.seen.insert(path.to_owned())
            || !matches!(
                self.manifest
                    .entries
                    .get(path.to_str().ok_or(ArtifactError::UnsafeArchive)?),
                Some(ManifestEntry::Directory)
            )
        {
            return Err(ArtifactError::UnsafeArchive);
        }
        Ok(())
    }

    fn write(
        &mut self,
        relative: &Path,
        reported_size: u64,
        reader: &mut impl Read,
    ) -> Result<(), ArtifactError> {
        safe_relative(relative)?;
        if !self.seen.insert(relative.to_owned()) {
            return Err(ArtifactError::UnsafeArchive);
        }
        let Some(ManifestEntry::File {
            sha256,
            size,
            executable,
        }) = self
            .manifest
            .entries
            .get(relative.to_str().ok_or(ArtifactError::UnsafeArchive)?)
        else {
            return Err(ArtifactError::UnsafeArchive);
        };
        if reported_size != *size {
            return Err(ArtifactError::HashMismatch);
        }
        let mut file = open_regular(&self.destination.join(relative), true)?;
        let mut hash = Sha256::new();
        let mut copied = 0u64;
        let mut buffer = [0; 64 * 1024];
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            copied = copied
                .checked_add(read as u64)
                .ok_or(ArtifactError::Budget)?;
            if copied > *size {
                return Err(ArtifactError::Budget);
            }
            hash.update(&buffer[..read]);
            file.write_all(&buffer[..read])?;
        }
        if copied != *size || hex::encode(hash.finalize()) != sha256.to_lowercase() {
            return Err(ArtifactError::HashMismatch);
        }
        set_executable_mode(&file, *executable)?;
        file.sync_all()?;
        self.files.insert(relative.to_owned());
        Ok(())
    }
}

/// One-shot streaming download: exact size and digest are signature-bound.
/// Destinations are never replaced; failure leaves no partial destination file.
pub async fn download_archive(
    manifest: &VerifiedManifest,
    destination: &Path,
    max_bytes: u64,
    timeout: Duration,
) -> Result<(), ArtifactError> {
    crate::init_tls();
    if max_bytes == 0 || timeout.is_zero() || manifest.manifest.archive_bytes > max_bytes {
        return Err(ArtifactError::Budget);
    }
    reject_symlink_ancestors(destination)?;
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    ensure_safe_directory(parent)?;
    let stage = tempfile::NamedTempFile::new_in(parent)?;
    let mut output = tokio::fs::File::from_std(stage.reopen()?);
    let client = reqwest::Client::builder()
        .https_only(true)
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|_| ArtifactError::Download("cannot construct HTTPS client".to_owned()))?;
    let response = client
        .get(&manifest.manifest.archive_url)
        .send()
        .await
        .map_err(|_| ArtifactError::Download("request failed".to_owned()))?;
    if !response.status().is_success() {
        return Err(ArtifactError::Download(format!(
            "HTTP {}",
            response.status().as_u16()
        )));
    }
    if response
        .content_length()
        .is_some_and(|bytes| bytes > max_bytes || bytes != manifest.manifest.archive_bytes)
    {
        return Err(ArtifactError::Budget);
    }
    let mut stream = response.bytes_stream();
    let mut hash = Sha256::new();
    let mut total = 0u64;
    use tokio::io::AsyncWriteExt;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| ArtifactError::Download("body interrupted".to_owned()))?;
        total = total
            .checked_add(chunk.len() as u64)
            .ok_or(ArtifactError::Budget)?;
        if total > max_bytes || total > manifest.manifest.archive_bytes {
            return Err(ArtifactError::Budget);
        }
        hash.update(&chunk);
        output.write_all(&chunk).await?;
    }
    if total != manifest.manifest.archive_bytes
        || hex::encode(hash.finalize()) != manifest.manifest.archive_sha256.to_lowercase()
    {
        return Err(ArtifactError::HashMismatch);
    }
    output.sync_all().await?;
    drop(output);
    stage
        .persist_noclobber(destination)
        .map_err(|error| ArtifactError::Io(error.error))?;
    sync_directory(parent)?;
    Ok(())
}

fn copy_verified_snapshot(
    source: &mut File,
    snapshot: &mut File,
    manifest: &ReleaseManifest,
) -> Result<(), ArtifactError> {
    if source.metadata()?.len() != manifest.archive_bytes {
        return Err(ArtifactError::HashMismatch);
    }
    let mut hash = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = source.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total = total
            .checked_add(count as u64)
            .ok_or(ArtifactError::Budget)?;
        if total > manifest.archive_bytes {
            return Err(ArtifactError::Budget);
        }
        hash.update(&buffer[..count]);
        snapshot.write_all(&buffer[..count])?;
    }
    if total != manifest.archive_bytes
        || hex::encode(hash.finalize()) != manifest.archive_sha256.to_lowercase()
    {
        return Err(ArtifactError::HashMismatch);
    }
    snapshot.sync_all()?;
    snapshot.seek(SeekFrom::Start(0))?;
    Ok(())
}

pub fn sha256_file(path: &Path) -> Result<String, ArtifactError> {
    let mut file = open_read(path, false)?;
    let digest = digest_reader(&mut file, None)?;
    verify_path_identity(&file, path)?;
    Ok(digest)
}
fn digest_reader(
    reader: &mut impl Read,
    expected_bytes: Option<u64>,
) -> Result<String, ArtifactError> {
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        bytes = bytes
            .checked_add(count as u64)
            .ok_or(ArtifactError::Budget)?;
        if expected_bytes.is_some_and(|expected| bytes > expected) {
            return Err(ArtifactError::HashMismatch);
        }
        hash.update(&buffer[..count]);
    }
    if expected_bytes.is_some_and(|expected| bytes != expected) {
        return Err(ArtifactError::HashMismatch);
    }
    Ok(hex::encode(hash.finalize()))
}
fn valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn portable_name(path: &Path) -> Result<String, ArtifactError> {
    let mut names = Vec::new();
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(ArtifactError::UnsafeArchive);
        };
        let name = name.to_str().ok_or(ArtifactError::UnsafeArchive)?;
        if name.contains(['/', '\\']) {
            return Err(ArtifactError::UnsafeArchive);
        }
        names.push(name);
    }
    let name = names.join("/");
    safe_relative(Path::new(&name))?;
    Ok(name)
}
fn canonical_archive_path(path: &Path, directory: bool) -> Result<PathBuf, ArtifactError> {
    let text = path.to_str().ok_or(ArtifactError::UnsafeArchive)?;
    let path = PathBuf::from(if directory {
        text.trim_end_matches('/')
    } else {
        text
    });
    safe_relative(&path)?;
    Ok(path)
}

pub(crate) fn safe_relative(path: &Path) -> Result<(), ArtifactError> {
    let text = path.to_str().ok_or(ArtifactError::UnsafeArchive)?;
    if text.is_empty()
        || text.len() > 4096
        || text.contains(['\\', ':'])
        || text.chars().any(char::is_control)
        || !path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(ArtifactError::UnsafeArchive);
    }
    for (depth, part) in text.split('/').enumerate() {
        let stem = part.split('.').next().unwrap_or("").to_ascii_uppercase();
        if depth >= 128
            || part.is_empty()
            || matches!(part, "." | "..")
            || part.ends_with(['.', ' '])
            || part.contains(['<', '>', '"', '|', '?', '*'])
            || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && matches!(stem.as_bytes()[3], b'1'..=b'9'))
        {
            return Err(ArtifactError::UnsafeArchive);
        }
    }
    Ok(())
}
pub(crate) fn reject_symlink_ancestors(path: &Path) -> Result<(), ArtifactError> {
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ArtifactError::UnsafeArchive);
    }
    for ancestor in path.ancestors() {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if is_link(&metadata) => return Err(ArtifactError::UnsafeArchive),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}
fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_type().is_symlink() || metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}
fn ensure_safe_directory(path: &Path) -> Result<(), ArtifactError> {
    reject_symlink_ancestors(path)?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    reject_symlink_ancestors(path)?;
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(ArtifactError::UnsafeArchive);
    }
    Ok(())
}
fn no_follow(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
}
fn check_regular(file: &File, reject_hard_links: bool) -> Result<(), ArtifactError> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_link(&metadata) {
        return Err(ArtifactError::UnsafeArchive);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if reject_hard_links && metadata.nlink() != 1 {
            return Err(ArtifactError::UnsafeArchive);
        }
    }
    #[cfg(not(unix))]
    let _ = reject_hard_links;
    Ok(())
}
fn verify_path_identity(file: &File, path: &Path) -> Result<(), ArtifactError> {
    let metadata = fs::symlink_metadata(path)?;
    if is_link(&metadata) {
        return Err(ArtifactError::UnsafeArchive);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let opened = file.metadata()?;
        if opened.ino() != metadata.ino() || opened.dev() != metadata.dev() {
            return Err(ArtifactError::UnsafeArchive);
        }
    }
    #[cfg(not(unix))]
    let _ = file;
    Ok(())
}
fn open_read(path: &Path, reject_hard_links: bool) -> Result<File, ArtifactError> {
    reject_symlink_ancestors(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    no_follow(&mut options);
    let file = options.open(path)?;
    check_regular(&file, reject_hard_links)?;
    verify_path_identity(&file, path)?;
    Ok(file)
}
fn open_regular(path: &Path, exclusive: bool) -> Result<File, ArtifactError> {
    reject_symlink_ancestors(path)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    if exclusive {
        options.create_new(true);
    } else {
        options.create(true).truncate(false);
    }
    no_follow(&mut options);
    let file = options.open(path)?;
    check_regular(&file, true)?;
    verify_path_identity(&file, path)?;
    Ok(file)
}
fn read_bounded_regular(path: &Path, maximum: usize) -> Result<Vec<u8>, ArtifactError> {
    let mut file = open_read(path, true)?;
    if file.metadata()?.len() > maximum as u64 {
        return Err(ArtifactError::Budget);
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(maximum as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > maximum {
        return Err(ArtifactError::Budget);
    }
    verify_path_identity(&file, path)?;
    Ok(bytes)
}
fn write_new(path: &Path, bytes: &[u8]) -> Result<(), ArtifactError> {
    let mut file = open_regular(path, true)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}
fn set_executable_mode(file: &File, executable: bool) -> Result<(), ArtifactError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(if executable {
            0o755
        } else {
            0o644
        }))?;
    }
    #[cfg(not(unix))]
    let _ = (file, executable);
    Ok(())
}
fn sync_directory(path: &Path) -> Result<(), ArtifactError> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
fn sync_tree_directories(root: &Path, manifest: &ReleaseManifest) -> Result<(), ArtifactError> {
    for (path, entry) in manifest.entries.iter().rev() {
        if matches!(entry, ManifestEntry::Directory) {
            sync_directory(&root.join(path))?;
        }
    }
    sync_directory(root)
}
fn publish_noreplace(source: &Path, destination: &Path) -> Result<(), ArtifactError> {
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            source,
            rustix::fs::CWD,
            destination,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(|error| {
            if error == rustix::io::Errno::EXIST {
                ArtifactError::ExistingInstallation
            } else {
                ArtifactError::Io(error.into())
            }
        })?;
    }
    #[cfg(windows)]
    {
        // Modern Windows std::fs::rename may replace an existing empty
        // directory. Use the native no-replace operation, without a racy
        // existence check or the library's non-atomic fallback.
        renamest::rename_exclusive(source, destination).map_err(|error| {
            // Windows can report access denied for an existing directory.
            // This check only classifies an already-failed no-replace call;
            // it never decides whether an overwriting rename is allowed.
            if error.kind() == io::ErrorKind::AlreadyExists
                || (matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::DirectoryNotEmpty
                ) && fs::symlink_metadata(destination).is_ok())
            {
                ArtifactError::ExistingInstallation
            } else {
                ArtifactError::Io(error)
            }
        })?;
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        windows
    )))]
    {
        let _ = (source, destination);
        return Err(ArtifactError::InvalidManifest(
            "atomic no-replace publication is unsupported on this platform".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    fn raw_manifest(bytes: &[u8]) -> ReleaseManifest {
        let digest = hex::encode(Sha256::digest(bytes));
        ReleaseManifest {
            schema_version: 1,
            version: "1.0.0".into(),
            platform: "linux-x64".into(),
            archive_url: "https://example.invalid/engine".into(),
            archive_sha256: digest.clone(),
            archive_bytes: bytes.len() as u64,
            archive_format: ArchiveFormat::File,
            executable: "engine".into(),
            executable_sha256: digest.clone(),
            unpacked_bytes: bytes.len() as u64,
            file_count: 1,
            entries: [(
                "engine".into(),
                ManifestEntry::File {
                    sha256: digest,
                    size: bytes.len() as u64,
                    executable: true,
                },
            )]
            .into(),
        }
    }

    #[test]
    fn extraction_snapshot_remains_bound_to_open_source_after_path_replacement() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let archive = root.join("archive");
        fs::write(&archive, b"trusted").unwrap();
        let mut source = open_read(&archive, false).unwrap();
        let original = root.join("opened-original");
        fs::rename(&archive, &original).unwrap();
        fs::write(&archive, b"changed").unwrap();
        let mut snapshot = open_regular(&root.join("snapshot"), true).unwrap();
        let manifest = raw_manifest(b"trusted");
        copy_verified_snapshot(&mut source, &mut snapshot, &manifest).unwrap();
        // Mutation of both external paths after verification cannot affect the
        // task-owned verified snapshot that the extractor actually reads.
        fs::write(&archive, b"mutated").unwrap();
        fs::write(&original, b"mutated").unwrap();
        let mut bytes = Vec::new();
        snapshot.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"trusted");
    }

    #[test]
    fn snapshot_hash_rejects_same_length_external_mutation() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let archive = root.join("archive");
        fs::write(&archive, b"trusted").unwrap();
        let mut source = open_read(&archive, false).unwrap();
        fs::write(&archive, b"mutated").unwrap();
        let mut snapshot = open_regular(&root.join("snapshot"), true).unwrap();
        assert!(matches!(
            copy_verified_snapshot(&mut source, &mut snapshot, &raw_manifest(b"trusted")),
            Err(ArtifactError::HashMismatch)
        ));
    }

    #[test]
    fn atomic_publication_does_not_replace_a_competing_empty_directory() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let destination = root.path().join("destination");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("engine"), b"verified engine").unwrap();
        fs::create_dir(&destination).unwrap();
        assert!(matches!(
            publish_noreplace(&source, &destination),
            Err(ArtifactError::ExistingInstallation)
        ));
        assert_eq!(fs::read(source.join("engine")).unwrap(), b"verified engine");
        assert_eq!(fs::read_dir(destination).unwrap().count(), 0);
    }
}
