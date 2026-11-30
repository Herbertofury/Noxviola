//! Persistent browser identities and an exclusive process-lifetime profile lease.
//!
//! Lock files remain in place after close: unlinking an active OS lock can create
//! two independently locked inodes and allow two browser writers into one profile.

use crate::config::{ConfigError, FingerprintSeed, SEED_MAX, SEED_MIN};
use fs2::FileExt;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};
use thiserror::Error;

pub const PROFILE_SEED_FILE: &str = ".cloakbrowser-seed";
pub const PROFILE_LOCK_FILE: &str = ".noxviola-profile.lock";

#[derive(Debug, Error)]
pub enum ProfileError {
    #[error("profile is already in use: {0}")]
    Busy(PathBuf),
    #[error("profile path is not safe: {0}")]
    UnsafePath(&'static str),
    #[error("fingerprint seed is corrupt; original bytes were preserved at {0}")]
    CorruptSeed(PathBuf),
    #[error("profile operation failed: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Config(#[from] ConfigError),
}

#[derive(Debug)]
pub struct ProfileLease {
    path: PathBuf,
    lock: File,
}

impl ProfileLease {
    /// Acquire without waiting. Two sessions must never write the same browser
    /// database concurrently; callers can present Busy and select another profile.
    pub fn acquire(path: impl AsRef<Path>) -> Result<Self, ProfileError> {
        let path = prepare_directory(path.as_ref())?;
        let lock_path = path.join(PROFILE_LOCK_FILE);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        no_follow(&mut options);
        let lock = options.open(&lock_path)?;
        verify_regular_file(&lock)?;
        verify_path_identity(&lock, &lock_path)?;
        match lock.try_lock_exclusive() {
            Ok(()) => Ok(Self { path, lock }),
            Err(error) if lock_contended(&error) => Err(ProfileError::Busy(path)),
            Err(error) => Err(ProfileError::Io(error)),
        }
    }

    /// Resolve a portable named profile. Names are one cross-platform directory
    /// component, never a path; relative traversal and Windows device names fail.
    pub fn under_root(root: impl AsRef<Path>, name: &str) -> Result<Self, ProfileError> {
        validate_profile_name(name)?;
        let root = prepare_directory(root.as_ref())?;
        Self::acquire(root.join(name))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Create a named engine-data child without following a pre-existing link.
    pub fn subdirectory(&self, name: &str) -> Result<PathBuf, ProfileError> {
        validate_profile_name(name)?;
        prepare_directory(&self.path.join(name))
    }

    /// Keep exclusion compatible with an older application lock filename while
    /// using the same no-follow and single-link protections as the main lease.
    pub fn lock_compatibility_file(&self, name: &str) -> Result<File, ProfileError> {
        validate_profile_name(name)?;
        let path = self.path.join(name);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        no_follow(&mut options);
        let file = options.open(&path)?;
        verify_regular_file(&file)?;
        verify_path_identity(&file, &path)?;
        file.try_lock_exclusive().map_err(|error| {
            if lock_contended(&error) {
                ProfileError::Busy(self.path.clone())
            } else {
                ProfileError::Io(error)
            }
        })?;
        Ok(file)
    }

    /// An explicit seed or disabled fingerprinting never reads/writes stored
    /// identity. Corrupt data fails visibly, rather than silently rotating identity.
    pub fn seed(
        &self,
        explicit: Option<FingerprintSeed>,
        enabled: bool,
    ) -> Result<Option<FingerprintSeed>, ProfileError> {
        if let Some(seed) = explicit {
            return Ok(Some(seed));
        }
        if !enabled {
            return Ok(None);
        }
        let path = self.path.join(PROFILE_SEED_FILE);
        match read_seed(&path) {
            Ok(seed) => return Ok(Some(seed)),
            Err(ProfileError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let seed = FingerprintSeed::random()?;
        let mut temporary = tempfile::Builder::new()
            .prefix(".noxviola-seed-")
            .tempfile_in(&self.path)?;
        writeln!(temporary, "{seed}")?;
        temporary.as_file().sync_all()?;
        match temporary.persist_noclobber(&path) {
            Ok(file) => {
                file.sync_all()?;
                sync_directory(&self.path)?;
                Ok(Some(seed))
            }
            // Another compatible process may have published a seed without our
            // session lock. Never replace its identity: use the published value.
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                Ok(Some(read_seed(&path)?))
            }
            Err(error) => Err(ProfileError::Io(error.error)),
        }
    }
}

impl Drop for ProfileLease {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.lock);
    }
}

fn lock_contended(error: &io::Error) -> bool {
    // fs2 uses ERROR_LOCK_VIOLATION on Windows, which std does not classify as
    // WouldBlock. Compare the library's native code without hiding other I/O
    // failures behind a Busy result.
    error.kind() == io::ErrorKind::WouldBlock
        || error
            .raw_os_error()
            .is_some_and(|code| Some(code) == fs2::lock_contended_error().raw_os_error())
}

fn read_seed(path: &Path) -> Result<FingerprintSeed, ProfileError> {
    let mut options = OpenOptions::new();
    options.read(true);
    no_follow(&mut options);
    let file = options.open(path)?;
    verify_regular_file(&file)?;
    verify_path_identity(&file, path)?;
    let mut bytes = Vec::with_capacity(16);
    file.take(65).read_to_end(&mut bytes)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| ProfileError::CorruptSeed(path.to_owned()))?
        .trim_matches(|character: char| character.is_ascii_whitespace());
    if bytes.len() > 64 || text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ProfileError::CorruptSeed(path.to_owned()));
    }
    let value: u32 = text
        .parse()
        .map_err(|_| ProfileError::CorruptSeed(path.to_owned()))?;
    if !(SEED_MIN..=SEED_MAX).contains(&value) {
        return Err(ProfileError::CorruptSeed(path.to_owned()));
    }
    Ok(FingerprintSeed::new(value)?)
}

fn validate_profile_name(name: &str) -> Result<(), ProfileError> {
    if name.is_empty()
        || name.len() > 128
        || name.trim() != name
        || name.ends_with('.')
        || matches!(name, "." | "..")
        || name
            .chars()
            .any(|c| c.is_control() || ['/', '\\', ':', '<', '>', '"', '|', '?', '*'].contains(&c))
    {
        return Err(ProfileError::UnsafePath(
            "profile name must be a single portable directory name",
        ));
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    if ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && matches!(stem.as_bytes()[3], b'1'..=b'9')
    {
        return Err(ProfileError::UnsafePath(
            "profile name is reserved by Windows",
        ));
    }
    Ok(())
}

fn prepare_directory(path: &Path) -> Result<PathBuf, ProfileError> {
    if path.as_os_str().is_empty() {
        return Err(ProfileError::UnsafePath("empty profile path"));
    }
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut cursor = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(_) => {
                // A Windows drive prefix (including \\?\C:) is not a
                // directory. Inspect it only after RootDir completes the
                // rooted path; querying the bare verbatim prefix fails with
                // ERROR_INVALID_FUNCTION before any profile can be opened.
                cursor.push(component.as_os_str());
                continue;
            }
            Component::ParentDir => {
                return Err(ProfileError::UnsafePath(
                    "parent traversal is not permitted",
                ));
            }
            Component::CurDir => continue,
            _ => cursor.push(component.as_os_str()),
        }
        match fs::symlink_metadata(&cursor) {
            Ok(metadata) => verify_directory(&metadata)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let builder = fs::DirBuilder::new();
                #[cfg(unix)]
                let mut builder = builder;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                match builder.create(&cursor) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
                verify_directory(&fs::symlink_metadata(&cursor)?)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(cursor)
}

fn verify_directory(metadata: &fs::Metadata) -> Result<(), ProfileError> {
    if !metadata.is_dir() || metadata.file_type().is_symlink() || is_reparse_point(metadata) {
        return Err(ProfileError::UnsafePath(
            "profile ancestors must be real directories, not links or reparse points",
        ));
    }
    Ok(())
}

fn verify_regular_file(file: &File) -> Result<(), ProfileError> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_reparse_point(&metadata) {
        return Err(ProfileError::UnsafePath(
            "profile metadata must be a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(ProfileError::UnsafePath(
                "profile metadata cannot be hard-linked",
            ));
        }
    }
    Ok(())
}

fn verify_path_identity(file: &File, path: &Path) -> Result<(), ProfileError> {
    let path_metadata = fs::symlink_metadata(path)?;
    if path_metadata.file_type().is_symlink() || is_reparse_point(&path_metadata) {
        return Err(ProfileError::UnsafePath(
            "profile metadata cannot be a link or reparse point",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let open_metadata = file.metadata()?;
        if open_metadata.dev() != path_metadata.dev() || open_metadata.ino() != path_metadata.ino()
        {
            return Err(ProfileError::UnsafePath(
                "profile metadata changed while opening it",
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = file;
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
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        false
    }
}

fn sync_directory(path: &Path) -> Result<(), ProfileError> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
