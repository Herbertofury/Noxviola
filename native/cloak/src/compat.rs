//! Executable, checksum-verified transition adapters retained from CloakBrowser.
//!
//! The Rust API remains independent of Python, JavaScript and .NET. These
//! adapters preserve the complete upstream SDK surface during conversion.
//! Verification checks the pinned source snapshot; it does not attest external
//! interpreters, installed dependencies, generated builds, or browser binaries.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs,
    path::{Component, Path, PathBuf},
    process::Stdio,
};
use thiserror::Error;

pub const REFERENCE_COMMIT: &str = "8a5dafd5520f003f4ec646589694f1e943ce83b1";
pub const MANIFEST_JSON: &str = include_str!("../compat/manifest.json");

#[derive(Debug, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub reference_repository: String,
    pub reference_commit: String,
    pub wrapper_version: String,
    pub source_license: String,
    pub files: BTreeMap<String, SourceFile>,
}

#[derive(Debug, Deserialize)]
pub struct SourceFile {
    pub sha256: String,
    pub bytes: u64,
    pub executable: bool,
    pub git_blob: String,
}

#[derive(Debug, Serialize)]
pub struct Verification {
    pub reference_commit: String,
    pub wrapper_version: String,
    pub source_license: String,
    pub verified_files: usize,
    pub verified_bytes: u64,
    pub root: PathBuf,
    pub external_dependencies_verified: bool,
}

#[derive(Debug, Error)]
pub enum CompatError {
    #[error("compatibility source manifest is invalid: {0}")]
    Manifest(String),
    #[error("compatibility source root is unavailable; use --source-root or NOXVIOLA_COMPAT_ROOT")]
    MissingRoot,
    #[error("compatibility source failed verification: {0}")]
    Integrity(String),
    #[error("compatibility source I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("compatibility environment path is invalid")]
    Environment,
    #[error(
        "JavaScript adapter is not built; run npm ci and npm run build in the verified source js directory"
    )]
    JavaScriptBuildMissing,
    #[error(transparent)]
    Runtime(#[from] crate::runtime::RuntimeError),
}

#[derive(clap::Args)]
pub struct CliArgs {
    /// Directory containing the exact preserved upstream source snapshot.
    #[arg(long, global = true)]
    source_root: Option<PathBuf>,
    /// Interpreter executable; defaults to python3/python, node, or dotnet.
    #[arg(long, global = true)]
    interpreter: Option<OsString>,
    #[command(subcommand)]
    action: CliAction,
}

#[derive(clap::Args)]
#[command(disable_help_flag = true)]
struct Passthrough {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    arguments: Vec<OsString>,
}

#[derive(clap::Subcommand)]
enum CliAction {
    /// Check all preserved source files against their pinned SHA-256 hashes.
    Verify,
    /// Run the original Python account, resolver and diagnostic CLI.
    Python(Passthrough),
    /// Run the original CDP server with its full upstream option surface.
    Serve(Passthrough),
    /// Run the original interactive browser diagnostic tool.
    Test(Passthrough),
    /// Run the original explicit Widevine acquisition helper.
    FetchWidevine(Passthrough),
    /// Run the built JavaScript CLI.
    Js(Passthrough),
    /// Build/run the preserved .NET CLI.
    Dotnet(Passthrough),
}

/// Run a verified retained command under the same process ownership supervisor
/// used by the native engine. Returns its exit status; verification prints JSON.
pub async fn run_cli(args: CliArgs) -> Result<Option<std::process::ExitStatus>, CompatError> {
    let bundle = SourceBundle::locate(args.source_root.as_deref())?;
    let (target, passthrough) = match args.action {
        CliAction::Verify => {
            let json = serde_json::to_string_pretty(&bundle.verify()?)
                .map_err(|error| CompatError::Manifest(error.to_string()))?;
            println!("{json}");
            return Ok(None);
        }
        CliAction::Python(values) => (Target::Python, values),
        CliAction::Serve(values) => (Target::Serve, values),
        CliAction::Test(values) => (Target::Test, values),
        CliAction::FetchWidevine(values) => (Target::FetchWidevine, values),
        CliAction::Js(values) => (Target::Js, values),
        CliAction::Dotnet(values) => (Target::Dotnet, values),
    };
    // These upstream scripts inspect flags manually and acquire an engine
    // before inspecting them. Handle help locally so asking for usage cannot
    // start a license claim, download a browser, or run live diagnostic sites.
    if matches!(target, Target::Serve | Target::Test)
        && passthrough
            .arguments
            .iter()
            .any(|value| value == "--help" || value == "-h")
    {
        bundle.verify()?;
        match target {
            Target::Serve => println!(
                "Retained cloakserve options:\n  --port=PORT\n  --data-dir=PATH\n  --idle-timeout=SECONDS\n  --exit-after-idle=SECONDS\n  --keep-profiles\n  --headless=false\n  --fingerprint=SEED\n  --fingerprint-locale=LOCALE\n  --fingerprint-timezone=TIMEZONE\nAdditional engine arguments pass through unchanged.\nNormal execution uses the caller's CloakBrowser license and engine configuration."
            ),
            Target::Test => println!(
                "Retained cloaktest options:\n  --headed\n  --proxy URL\n  --no-screenshots (enabled by this command)\nNormal execution runs the original live browser diagnostic suite."
            ),
            _ => unreachable!(),
        }
        return Ok(None);
    }
    let interpreter = args
        .interpreter
        .unwrap_or_else(|| target.default_interpreter().into());
    let command = bundle.command(target, &interpreter, &passthrough.arguments)?;
    Ok(Some(crate::runtime::run_compat_command(command).await?))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
pub enum Target {
    /// Original Python CLI: install, info, update, clear-cache, login and logout.
    Python,
    /// Original CDP server, including its complete query and idle-exit behavior.
    Serve,
    /// Original interactive browser diagnostic command.
    Test,
    /// Original Widevine acquisition helper; invoked only on explicit request.
    FetchWidevine,
    /// Original JavaScript CLI; requires the preserved package to be built.
    Js,
    /// Original .NET CLI; requires the .NET SDK and project dependencies.
    Dotnet,
}

impl Target {
    pub fn default_interpreter(self) -> &'static str {
        match self {
            Self::Js => "node",
            Self::Dotnet => "dotnet",
            _ if cfg!(windows) => "python",
            _ => "python3",
        }
    }
}

#[derive(Debug)]
pub struct SourceBundle {
    root: PathBuf,
    manifest: Manifest,
}

impl SourceBundle {
    /// Resolve an explicit bundle, an environment override, or an adjacent/source
    /// checkout bundle. A supplied override never silently falls back elsewhere.
    pub fn locate(explicit: Option<&Path>) -> Result<Self, CompatError> {
        let root = if let Some(root) = explicit {
            root.to_owned()
        } else if let Some(root) = std::env::var_os("NOXVIOLA_COMPAT_ROOT") {
            PathBuf::from(root)
        } else {
            let adjacent = std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(|parent| parent.join("compat/upstream")));
            let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("compat/upstream");
            adjacent.filter(|path| path.is_dir()).unwrap_or(checkout)
        };
        Self::open(root)
    }

    pub fn open(root: impl AsRef<Path>) -> Result<Self, CompatError> {
        let root = root.as_ref();
        let metadata = fs::symlink_metadata(root).map_err(|_| CompatError::MissingRoot)?;
        if !metadata.is_dir() || linked(&metadata) {
            return Err(CompatError::Integrity(
                "source root is not a real directory".into(),
            ));
        }
        let manifest: Manifest = serde_json::from_str(MANIFEST_JSON)
            .map_err(|error| CompatError::Manifest(error.to_string()))?;
        if manifest.schema_version != 1 || manifest.reference_commit != REFERENCE_COMMIT {
            return Err(CompatError::Manifest("unexpected reference version".into()));
        }
        Ok(Self {
            root: fs::canonicalize(root)?,
            manifest,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn verify(&self) -> Result<Verification, CompatError> {
        let mut bytes = 0_u64;
        for (relative, expected) in &self.manifest.files {
            let path = self.checked_source(relative)?;
            let metadata = fs::metadata(&path)?;
            if metadata.len() != expected.bytes {
                return Err(CompatError::Integrity(relative.clone()));
            }
            let content = fs::read(&path)?;
            if hex::encode(Sha256::digest(&content)) != expected.sha256 {
                return Err(CompatError::Integrity(relative.clone()));
            }
            bytes += content.len() as u64;
        }
        Ok(Verification {
            reference_commit: self.manifest.reference_commit.clone(),
            wrapper_version: self.manifest.wrapper_version.clone(),
            source_license: self.manifest.source_license.clone(),
            verified_files: self.manifest.files.len(),
            verified_bytes: bytes,
            root: self.root.clone(),
            external_dependencies_verified: false,
        })
    }

    fn checked_source(&self, relative: &str) -> Result<PathBuf, CompatError> {
        let mut path = self.root.clone();
        let components: Vec<_> = Path::new(relative).components().collect();
        if components.is_empty() {
            return Err(CompatError::Manifest("empty source path".into()));
        }
        for (index, component) in components.iter().enumerate() {
            let Component::Normal(name) = component else {
                return Err(CompatError::Manifest("non-relative source path".into()));
            };
            path.push(name);
            let metadata =
                fs::symlink_metadata(&path).map_err(|_| CompatError::Integrity(relative.into()))?;
            if linked(&metadata)
                || (index + 1 == components.len() && !metadata.is_file())
                || (index + 1 < components.len() && !metadata.is_dir())
            {
                return Err(CompatError::Integrity(relative.into()));
            }
        }
        Ok(path)
    }

    /// Verify source before constructing a command. Arguments are passed as
    /// individual OS strings, never through a shell, and are never logged.
    pub fn command(
        &self,
        target: Target,
        interpreter: &OsStr,
        arguments: &[OsString],
    ) -> Result<tokio::process::Command, CompatError> {
        self.verify()?;
        let program = Path::new(interpreter);
        // Interpreter paths are relative to the caller, not the source bundle
        // directory used as the child's working directory.
        let program = if program.is_relative() && program.components().count() > 1 {
            std::env::current_dir()?.join(program)
        } else {
            program.to_owned()
        };
        let mut command = tokio::process::Command::new(program);
        command.current_dir(&self.root);
        command
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        match target {
            Target::Python => {
                command.args(["-m", "cloakbrowser"]);
            }
            Target::Serve => {
                command.arg(self.checked_source("bin/cloakserve")?);
            }
            Target::Test => {
                // The preserved Docker wrapper is a three-line Bash script
                // that runs /app/examples/stealth_test.py. Express that same
                // invocation portably, using this verified source root.
                command
                    .arg("-u")
                    .arg(self.checked_source("examples/stealth_test.py")?)
                    .arg("--no-screenshots");
            }
            Target::FetchWidevine => {
                command.arg(self.checked_source("bin/fetch-widevine.py")?);
            }
            Target::Js => {
                let built = self.root.join("js/dist/cli.js");
                if !built.is_file() {
                    return Err(CompatError::JavaScriptBuildMissing);
                }
                command.arg(built);
            }
            Target::Dotnet => {
                command
                    .args(["run", "--project"])
                    .arg(
                        self.checked_source("dotnet/src/CloakBrowser.Cli/CloakBrowser.Cli.csproj")?,
                    )
                    .arg("--");
            }
        }
        if !matches!(target, Target::Js | Target::Dotnet) {
            let mut paths = vec![self.root.clone()];
            if let Some(existing) = std::env::var_os("PYTHONPATH") {
                paths.extend(std::env::split_paths(&existing));
            }
            command.env(
                "PYTHONPATH",
                std::env::join_paths(paths).map_err(|_| CompatError::Environment)?,
            );
            command.env("PYTHONDONTWRITEBYTECODE", "1");
        }
        command.args(arguments);
        Ok(command)
    }
}

fn linked(metadata: &fs::Metadata) -> bool {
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
