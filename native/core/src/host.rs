//! Versioned, local consumer launch boundary for the Noxviola native candidate.
//! This is a process-host contract, not a claim of embedded rendering or
//! engine-level multi-container support within one process.
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use url::Url;

pub const PROTOCOL: u32 = 1;
pub const LAUNCH_FLAG: &str = "--noxviola-host-stdio-v1";
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostLaunch {
    pub version: u32,
    pub consumer: String,
    pub profile: String,
    pub data_root: PathBuf,
    pub url: String,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.as_bytes()[0].is_ascii_lowercase()
        && id.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
}

impl HostLaunch {
    pub fn validate(&self) -> io::Result<()> {
        if self.version != PROTOCOL {
            return Err(invalid("unsupported Noxviola host protocol"));
        }
        if !valid_id(&self.consumer) || !valid_id(&self.profile) {
            return Err(invalid("consumer and profile must be lowercase portable identifiers"));
        }
        if !self.data_root.is_absolute() {
            return Err(invalid("a consumer-owned absolute data root is required"));
        }
        if self.url.chars().any(|c| c.is_control() || c.is_whitespace() || c == '\\') {
            return Err(invalid("invalid navigation URL"));
        }
        let url = Url::parse(&self.url).map_err(|_| invalid("invalid navigation URL"))?;
        if !matches!(url.scheme(), "https" | "http")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(invalid("only credential-free HTTP(S) navigation is supported"));
        }
        Ok(())
    }

    /// Caller must explicitly select an existing, consumer-owned data root.
    /// All managed descendants are namespaced, never a personal browser root.
    pub fn profile_dir(&self) -> io::Result<PathBuf> {
        self.validate()?;
        check_directory(&self.data_root)?;
        let root = fs::canonicalize(&self.data_root)?;
        let namespace = child_directory(&root, OsStr::new("noxviola-host-v1"))?;
        let consumer = child_directory(&namespace, OsStr::new(&format!("app-{}", self.consumer)))?;
        child_directory(&consumer, OsStr::new(&format!("profile-{}", self.profile)))
    }

    pub fn write_to(&self, mut out: impl Write) -> io::Result<()> {
        self.validate()?;
        let data = serde_json::to_vec(self).map_err(io::Error::other)?;
        if data.len() as u64 > MAX_REQUEST_BYTES {
            return Err(invalid("host request exceeds protocol input budget"));
        }
        out.write_all(&data)
    }

    pub fn read_from(input: impl Read) -> io::Result<Self> {
        let mut bytes = Vec::new();
        input.take(MAX_REQUEST_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_REQUEST_BYTES {
            return Err(invalid("host request exceeds protocol input budget"));
        }
        let request: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        request.validate()?;
        Ok(request)
    }

    /// Use only a user-selected, independently verified Noxviola executable.
    /// No shell, URL in process arguments, remote debug endpoint or personal profile.
    /// Exit status is process lifecycle evidence, not evidence of page rendering.
    pub fn run_verified(&self, executable: &Path) -> io::Result<std::process::ExitStatus> {
        let mut bytes = Vec::new();
        self.write_to(&mut bytes)?;
        if !executable.is_absolute() || !fs::metadata(executable)?.is_file() {
            return Err(invalid("an absolute verified browser executable is required"));
        }
        let mut child = Command::new(executable)
            .arg(LAUNCH_FLAG)
            .stdin(Stdio::piped())
            .spawn()?;
        let result = child.stdin.take().ok_or_else(|| io::Error::other("missing request pipe"))
            .and_then(|mut pipe| pipe.write_all(&bytes));
        if let Err(error) = result {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        child.wait()
    }
}

fn check_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(invalid("profile root must be an actual directory"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(invalid("profile directories must not be reparse points"));
        }
    }
    Ok(())
}

/// Prevent accidental traversal through an existing symlink or junction.
/// This is a local app-owned directory check, not a sandbox against a
/// concurrent hostile administrator or process with filesystem write access.
pub fn child_directory(parent: &Path, name: &OsStr) -> io::Result<PathBuf> {
    let relative = Path::new(name);
    if relative.components().count() != 1
        || !matches!(relative.components().next(), Some(std::path::Component::Normal(_)))
    {
        return Err(invalid("invalid managed directory component"));
    }
    let path = parent.join(relative);
    match fs::create_dir(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    check_directory(&path)?;
    let canonical = fs::canonicalize(&path)?;
    if canonical.parent() != Some(parent) {
        return Err(invalid("managed directory escapes its parent"));
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request(root: &Path) -> HostLaunch {
        HostLaunch {
            version: PROTOCOL,
            consumer: "mod-workshop".into(),
            profile: "creator".into(),
            data_root: root.to_path_buf(),
            url: "https://example.com/mod?id=42".into(),
        }
    }
    #[test]
    fn round_trip_and_namespace_separation() {
        let root = tempfile::tempdir().unwrap();
        let a = request(root.path());
        let mut bytes = vec![];
        a.write_to(&mut bytes).unwrap();
        assert_eq!(HostLaunch::read_from(bytes.as_slice()).unwrap(), a);
        let dir = a.profile_dir().unwrap();
        let mut b = a.clone();
        b.consumer = "mo2r".into();
        assert_ne!(dir, b.profile_dir().unwrap());
        b.consumer = a.consumer.clone();
        b.profile = "other".into();
        assert_ne!(dir, b.profile_dir().unwrap());
        assert_eq!(dir, a.profile_dir().unwrap());
    }
    #[test]
    fn rejects_unsafe_identifiers_and_urls() {
        let root = tempfile::tempdir().unwrap();
        let mut a = request(root.path());
        for id in ["../personal", "A", "", "a/b", "a\\b"] {
            a.profile = id.into();
            assert!(a.validate().is_err());
        }
        a.profile = "creator".into();
        for url in ["file:///etc/passwd", "javascript:alert(1)", "https://user:pw@example.com", "https://example.com/\n", "https:\\evil.com"] {
            a.url = url.into();
            assert!(a.validate().is_err());
        }
        a.url = "https://example.com".into();
        a.version = 2;
        assert!(a.validate().is_err());
        a.version = PROTOCOL;
        a.data_root = PathBuf::from("relative");
        assert!(a.validate().is_err());
    }
    #[test]
    fn rejects_oversize_input_and_duplicate_fields() {
        assert!(HostLaunch::read_from(std::io::repeat(b'x').take(MAX_REQUEST_BYTES + 1)).is_err());
        assert!(HostLaunch::read_from(&b"{\"version\":1,\"version\":1}"[..]).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn rejects_managed_symlink() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("noxviola-host-v1")).unwrap();
        assert!(request(root.path()).profile_dir().is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }
}
