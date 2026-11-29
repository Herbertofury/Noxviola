//! Native Servo bootstrap: one selected storage directory per browser process.
//! This selects real engine storage and holds the same lease as the automation
//! runtime. A persisted seed is identity state, not proof of renderer spoofing.
use crate::{
    config::FingerprintSeed,
    profile::{ProfileError, ProfileLease},
};
use serde::Serialize;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};
use thiserror::Error;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NativeProfileOptions {
    pub user_data_dir: Option<PathBuf>,
    pub profile: Option<String>,
    pub portable: bool,
    pub help: bool,
}

#[derive(Debug, Error)]
pub enum NativeProfileError {
    #[error("native browser option {0} needs a value")]
    MissingValue(&'static str),
    #[error("native browser received an unsupported option; use --help")]
    Unsupported,
    #[error("--portable and --user-data-dir cannot be combined")]
    ConflictingRoot,
    #[error("native browser profile name must be UTF-8")]
    Encoding,
    #[error("the application executable has no parent directory")]
    Executable,
    #[error(transparent)]
    Profile(#[from] ProfileError),
}

#[derive(Debug, Serialize)]
pub struct NativeProfileReceipt {
    pub directory: PathBuf,
    pub engine_directory: PathBuf,
    pub fingerprint_seed: FingerprintSeed,
    pub source_patch_parity_verified: bool,
}

pub struct NativeProfile {
    lease: ProfileLease,
    seed: FingerprintSeed,
}

impl NativeProfileOptions {
    /// Arguments exclude the executable. Servo content children are dispatched
    /// before this parser, preserving their IPC bootstrap without extra workers.
    pub fn parse(
        arguments: impl IntoIterator<Item = OsString>,
    ) -> Result<Self, NativeProfileError> {
        let mut result = Self::default();
        let mut arguments = arguments.into_iter();
        while let Some(argument) = arguments.next() {
            match argument.to_str() {
                Some("--help" | "-h") => result.help = true,
                Some("--portable") => result.portable = true,
                Some("--user-data-dir") => {
                    result.user_data_dir = Some(PathBuf::from(
                        arguments
                            .next()
                            .filter(|v| !v.is_empty())
                            .ok_or(NativeProfileError::MissingValue("--user-data-dir"))?,
                    ));
                }
                Some("--profile") => {
                    result.profile = Some(
                        arguments
                            .next()
                            .filter(|v| !v.is_empty())
                            .ok_or(NativeProfileError::MissingValue("--profile"))?
                            .into_string()
                            .map_err(|_| NativeProfileError::Encoding)?,
                    );
                }
                _ => return Err(NativeProfileError::Unsupported),
            }
        }
        if result.portable && result.user_data_dir.is_some() {
            return Err(NativeProfileError::ConflictingRoot);
        }
        Ok(result)
    }

    pub fn acquire(
        &self,
        legacy_directory: &Path,
        executable: &Path,
    ) -> Result<NativeProfile, NativeProfileError> {
        let directory = match &self.user_data_dir {
            Some(path) => path.clone(),
            None if self.portable => executable
                .parent()
                .ok_or(NativeProfileError::Executable)?
                .join("noxviola-data"),
            None => legacy_directory.to_owned(),
        };
        let lease = match &self.profile {
            Some(name) => ProfileLease::under_root(directory.join("profiles"), name)?,
            None => ProfileLease::acquire(directory)?,
        };
        let seed = lease.seed(None, true)?.expect("fingerprinting enabled");
        Ok(NativeProfile { lease, seed })
    }
}
impl NativeProfile {
    pub fn directory(&self) -> &Path {
        self.lease.path()
    }
    pub fn engine_directory(&self) -> PathBuf {
        self.directory().join("engine")
    }
    pub fn prepare_engine_directory(&self) -> Result<PathBuf, ProfileError> {
        self.lease.subdirectory("engine")
    }
    pub fn seed(&self) -> FingerprintSeed {
        self.seed
    }
    pub fn lock_legacy_session(&self) -> Result<std::fs::File, ProfileError> {
        self.lease.lock_compatibility_file("session.lock")
    }
    pub fn receipt(&self) -> NativeProfileReceipt {
        NativeProfileReceipt {
            directory: self.directory().to_owned(),
            engine_directory: self.engine_directory(),
            fingerprint_seed: self.seed,
            source_patch_parity_verified: false,
        }
    }
}

pub const NATIVE_PROFILE_HELP: &str = "Noxviola native browser\n\n  --portable             Store data beside the executable\n  --user-data-dir PATH    Use the selected storage root\n  --profile NAME         Open an independently locked named profile\n  --help                 Show these options\n\nEach profile selects real Servo engine storage. Fingerprint source patches and\nChrome extension equivalence are separate, unqualified engine capabilities.\n";
