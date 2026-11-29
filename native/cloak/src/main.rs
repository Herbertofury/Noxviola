use base64::Engine as _;
use clap::{Parser, Subcommand, ValueEnum};
use noxviola_cloak::{
    artifact::{self, VerifiedManifest},
    config::LaunchOptions,
    profile::ProfileLease,
    runtime::{self, EngineKind, LaunchRequest},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Parser)]
#[command(
    name = "noxviola-cloak",
    version,
    about = "Rust browser automation, portable identities, humanized input and signed engine artifacts"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Validate launch intent and print a redacted plan without launching.
    Plan {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        profile: Option<PathBuf>,
    },
    /// Run one browser job; all resources close when the job finishes.
    Run(RunArgs),
    /// Serve isolated browser profiles to CDP clients until Ctrl-C.
    Serve(ServeArgs),
    /// Create/reopen a named persistent identity and report its stable seed.
    Profile {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        name: String,
    },
    /// Verify/install an artifact using a pinned trusted Ed25519 public key.
    Artifact {
        #[command(subcommand)]
        command: ArtifactCommand,
    },
    /// Show evidence-bound coverage of the pinned CloakBrowser reference.
    Parity {
        #[arg(long)]
        require_complete: bool,
    },
    /// Show compiler target and installed executable integrity information.
    Info {
        #[arg(long)]
        executable: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Engine {
    Chromium,
    CloakChromium,
}
impl From<Engine> for EngineKind {
    fn from(value: Engine) -> Self {
        match value {
            Engine::Chromium => Self::Chromium,
            Engine::CloakChromium => Self::CloakChromium,
        }
    }
}

#[derive(clap::Args)]
struct RunArgs {
    #[arg(long)]
    executable: PathBuf,
    #[arg(long, value_enum, default_value = "chromium")]
    engine: Engine,
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    profile: Option<PathBuf>,
    #[arg(long, default_value = "noxviola-data")]
    data_dir: PathBuf,
    #[arg(long, default_value = "about:blank")]
    url: String,
    #[arg(long)]
    evaluate: Option<String>,
    #[arg(long)]
    screenshot: Option<PathBuf>,
    #[arg(long)]
    pdf: Option<PathBuf>,
    #[arg(long)]
    storage_state_out: Option<PathBuf>,
    #[arg(long)]
    input_plan: Option<PathBuf>,
    #[arg(long)]
    geoip_database: Option<PathBuf>,
    #[arg(long)]
    headed: bool,
    #[arg(long)]
    no_sandbox: bool,
    #[arg(long, default_value_t = 30)]
    startup_timeout_seconds: u64,
    /// Keep the job open until Ctrl-C after its requested work completes.
    #[arg(long)]
    wait: bool,
}

#[derive(clap::Args)]
struct ServeArgs {
    #[arg(long)]
    executable: PathBuf,
    #[arg(long, value_enum, default_value = "chromium")]
    engine: Engine,
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long, default_value = "noxviola-data")]
    data_dir: PathBuf,
    /// Local MaxMind city database used by on-demand GeoIP resolution.
    #[arg(long)]
    geoip_database: Option<PathBuf>,
    #[arg(long, default_value = "127.0.0.1:9222")]
    bind: std::net::SocketAddr,
    /// Read a token from this environment variable; never put the token in argv.
    #[arg(long, default_value = "NOXVIOLA_CDP_TOKEN")]
    token_env: String,
    #[arg(long, default_value_t = 8)]
    max_sessions: usize,
    /// Zero disables idle expiry. Nonzero uses one-shot activity timers.
    #[arg(long, default_value_t = 0)]
    idle_seconds: u64,
    #[arg(long)]
    keep_profiles: bool,
    #[arg(long)]
    public_base_url: Option<String>,
    #[arg(long)]
    no_sandbox: bool,
}

#[derive(Subcommand)]
enum ArtifactCommand {
    Verify(ArtifactArgs),
    Install {
        #[command(flatten)]
        artifact: ArtifactArgs,
        #[arg(long)]
        cache: PathBuf,
        #[arg(long, default_value_t = 2_147_483_648u64)]
        max_download_bytes: u64,
    },
}
#[derive(clap::Args)]
struct ArtifactArgs {
    #[arg(long)]
    manifest: PathBuf,
    #[arg(long)]
    signature: PathBuf,
    /// Base64 raw 32-byte trusted release-signing public key (not a secret).
    #[arg(long)]
    public_key: String,
    #[arg(long)]
    version: String,
    #[arg(long)]
    platform: String,
    #[arg(long)]
    archive: Option<PathBuf>,
}

#[tokio::main]
async fn main() {
    if let Err(error) = execute(Cli::parse()).await {
        eprintln!("{}", json!({"ok":false,"error":error.to_string()}));
        std::process::exit(1);
    }
}

async fn execute(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::Plan { config, profile } => {
            let options = read_options(&config).await?;
            let lease = profile.map(ProfileLease::acquire).transpose()?;
            let seed = lease
                .as_ref()
                .map(|lease| lease.seed(options.fingerprint_seed, options.needs_persistent_seed()))
                .transpose()?
                .flatten();
            let plan = options.prepare(seed, None)?;
            print_json(
                &json!({"ok":true,"headless":plan.headless,"arguments":plan.args,"fingerprint_seed":plan.fingerprint_seed,"timezone":plan.timezone,"locale":plan.locale,"extensions":plan.extension_paths,"proxy":plan.proxy.as_ref().map(|p|json!({"endpoint":p.server,"authenticated":p.has_credentials(),"bypass":p.bypass})),"context":{"viewport":plan.context.viewport,"no_viewport":plan.context.no_viewport,"header_count":plan.context.extra_http_headers.len(),"storage_state_supplied":plan.context.storage_state.is_some()},"engine_requirements":plan.engine_requirements,"launched":false,"source_patch_parity_verified":false}),
            );
        }
        Commands::Profile { root, name } => {
            let lease = ProfileLease::under_root(root, &name)?;
            let seed = lease.seed(None, true)?;
            print_json(
                &json!({"ok":true,"profile":lease.path(),"seed":seed,"locked_for_operation":true}),
            );
        }
        Commands::Run(args) => run(args).await?,
        Commands::Serve(args) => {
            let mut template = LaunchRequest::new(args.executable, args.data_dir.join("sessions"));
            template.engine = args.engine.into();
            template.geoip_database = args.geoip_database;
            template.options = match args.config {
                Some(path) => read_options(&path).await?,
                None => LaunchOptions {
                    stealth_args: template.engine == EngineKind::CloakChromium,
                    ..Default::default()
                },
            };
            if args.no_sandbox {
                template.options.sandbox = false;
            }
            let mut options = noxviola_cloak::server::ServeOptions::new(template);
            options.bind = args.bind;
            options.max_sessions = args.max_sessions;
            options.keep_profiles = args.keep_profiles;
            options.idle_timeout =
                (args.idle_seconds > 0).then(|| Duration::from_secs(args.idle_seconds));
            options.bearer_token = std::env::var(&args.token_env).ok();
            options.public_base_url = args.public_base_url;
            let auth_required = options.bearer_token.is_some();
            let server = noxviola_cloak::server::ServerHandle::start(options).await?;
            print_json(
                &json!({"ok":true,"address":server.address(),"auth_required":auth_required,"full_literal_parity":false}),
            );
            tokio::signal::ctrl_c().await?;
            print_json(&json!({"ok":true,"shutdown":server.shutdown().await?}));
        }
        Commands::Artifact { command } => match command {
            ArtifactCommand::Verify(args) => {
                let verified = read_manifest(&args).await?;
                if let Some(archive) = &args.archive
                    && artifact::sha256_file(archive)?
                        != verified.manifest().archive_sha256.to_lowercase()
                {
                    return Err(artifact::ArtifactError::HashMismatch.into());
                }
                print_json(
                    &json!({"ok":true,"signature_verified":true,"version":verified.manifest().version,"platform":verified.manifest().platform,"archive_verified":args.archive.is_some()}),
                );
            }
            ArtifactCommand::Install {
                artifact: args,
                cache,
                max_download_bytes,
            } => {
                let verified = read_manifest(&args).await?;
                let temp = if args.archive.is_none() {
                    tokio::fs::create_dir_all(&cache).await?;
                    Some(
                        tempfile::Builder::new()
                            .prefix(".download-")
                            .tempdir_in(&cache)?,
                    )
                } else {
                    None
                };
                let archive = match args.archive {
                    Some(path) => path,
                    None => {
                        let path = temp.as_ref().expect("download temp").path().join("archive");
                        artifact::download_archive(
                            &verified,
                            &path,
                            max_download_bytes,
                            Duration::from_secs(600),
                        )
                        .await?;
                        path
                    }
                };
                let installed = tokio::task::spawn_blocking(move || {
                    verified.install_from_archive(&archive, &cache)
                })
                .await??;
                print_json(&json!({"ok":true,"installed":installed}));
            }
        },
        Commands::Parity { require_complete } => {
            let report: Value = serde_json::from_str(include_str!("../parity.json"))?;
            let complete = report["full_literal_parity"] == true;
            print_json(&report);
            if require_complete && !complete {
                std::process::exit(3);
            }
        }
        Commands::Info { executable } => {
            let executable = executable
                .map(|path| {
                    artifact::sha256_file(&path).map(|hash| json!({"path":path,"sha256":hash}))
                })
                .transpose()?;
            print_json(
                &json!({"ok":true,"version":env!("CARGO_PKG_VERSION"),"os":std::env::consts::OS,"arch":std::env::consts::ARCH,"implementation_language":"Rust","external_engine":executable,"background_polling":false,"full_literal_parity":false}),
            );
        }
    }
    Ok(())
}

async fn run(args: RunArgs) -> Result<()> {
    let mut request = LaunchRequest::new(args.executable, args.data_dir.join("sessions"));
    request.engine = args.engine.into();
    request.options = match args.config {
        Some(path) => read_options(&path).await?,
        None => LaunchOptions {
            stealth_args: request.engine == EngineKind::CloakChromium,
            ..Default::default()
        },
    };
    if args.headed {
        request.options.headless = false;
    }
    if args.no_sandbox {
        request.options.sandbox = false;
    }
    request.profile = args.profile;
    request.geoip_database = args.geoip_database;
    request.startup_timeout = Duration::from_secs(args.startup_timeout_seconds);
    let base_url = request.options.context.base_url.clone();
    let browser = runtime::launch(request).await?;
    let work=async {
        let page=browser.context().new_page().await?;
        let url=runtime::resolve_navigation_url(&args.url,base_url.as_deref())?;
        page.goto(&url).await?;
        if let Some(path)=&args.input_plan {
            let plan:noxviola_cloak::humanize::InputPlan=serde_json::from_slice(&tokio::fs::read(path).await?)?;
            page.run_input_plan(&plan).await?;
        }
        let evaluation=match args.evaluate {Some(expression)=>Some(page.evaluate(&expression).await?),None=>None};
        if let Some(path)=&args.screenshot {write_new_output(path,&page.screenshot(Default::default()).await?).await?;}
        if let Some(path)=&args.pdf {write_new_output(path,&page.pdf(json!({"printBackground":true})).await?).await?;}
        if let Some(path)=&args.storage_state_out {browser.context().storage_state().await?.write(path).await?;}
        print_json(&json!({"ok":true,"launch":browser.receipt(),"url":url,"title":page.title().await?,"evaluation":evaluation,"screenshot":args.screenshot,"pdf":args.pdf,"storage_state":args.storage_state_out}));
        if args.wait {tokio::signal::ctrl_c().await?;}
        Ok::<_,Box<dyn std::error::Error+Send+Sync>>(())
    }.await;
    let closed = browser.close().await;
    work?;
    closed?;
    Ok(())
}

async fn read_options(path: &Path) -> Result<LaunchOptions> {
    let raw = tokio::fs::read(path).await?;
    serde_json::from_slice(&raw).map_err(|e| {
        format!(
            "invalid launch JSON at line {}, column {}",
            e.line(),
            e.column()
        )
        .into()
    })
}
async fn read_manifest(args: &ArtifactArgs) -> Result<VerifiedManifest> {
    let key: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(args.public_key.trim())?
        .try_into()
        .map_err(|_| "public key must decode to exactly 32 bytes")?;
    let raw = tokio::fs::read(&args.manifest).await?;
    let signature = tokio::fs::read_to_string(&args.signature).await?;
    Ok(VerifiedManifest::verify(
        &raw,
        &signature,
        &[key],
        &args.version,
        &args.platform,
    )?)
}
async fn write_new_output(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await?;
    }
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await?;
    file.write_all(bytes).await?;
    file.sync_all().await?;
    Ok(())
}
fn print_json(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).expect("JSON value serializes")
    );
}
