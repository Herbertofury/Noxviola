use base64::Engine as _;
use clap::{Parser, Subcommand, ValueEnum};
use noxviola_cloak::{
    artifact::{self, VerifiedManifest},
    config::{LaunchOptions, ProxyConfig, Viewport},
    engine,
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
    /// Run checksum-verified retained SDK tools during their Rust conversion.
    Compat(noxviola_cloak::compat::CliArgs),
    /// Validate launch intent and print a redacted plan without launching.
    Plan {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        profile: Option<PathBuf>,
        #[command(flatten)]
        launch: LaunchOverrides,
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
    #[command(visible_alias = "doctor")]
    Info {
        #[arg(long, env = "CLOAKBROWSER_BINARY_PATH")]
        executable: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "cloak-chromium")]
        engine: Engine,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        geoip_database: Option<PathBuf>,
        /// Local diagnostics do not launch the binary or validate a vendor key.
        #[arg(long, visible_alias = "no-launch")]
        quick: bool,
        /// Diagnostics always use JSON; accepted for upstream CLI compatibility.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        launch: LaunchOverrides,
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
    #[arg(long, env = "CLOAKBROWSER_BINARY_PATH")]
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
    #[command(flatten)]
    launch: LaunchOverrides,
    #[arg(long, default_value_t = 30)]
    startup_timeout_seconds: u64,
    /// Keep the job open until Ctrl-C after its requested work completes.
    #[arg(long)]
    wait: bool,
}

#[derive(clap::Args)]
struct ServeArgs {
    #[arg(long, env = "CLOAKBROWSER_BINARY_PATH")]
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
    /// Bound tracked commands when context defaults are configured, and Browser.close requests on every relay.
    /// Other direct-relay commands use socket backpressure.
    #[arg(long, default_value_t = 256)]
    max_in_flight_commands: usize,
    /// Zero disables idle expiry. Nonzero uses one-shot activity timers.
    #[arg(long, visible_alias = "idle-timeout", default_value_t = 0)]
    idle_seconds: u64,
    #[arg(long)]
    keep_profiles: bool,
    #[arg(long)]
    public_base_url: Option<String>,
    #[command(flatten)]
    launch: LaunchOverrides,
}

/// Omitted command-line options preserve the selected JSON configuration.
#[derive(clap::Args, Default)]
struct LaunchOverrides {
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    headless: Option<bool>,
    #[arg(long, conflicts_with = "headless")]
    headed: bool,
    #[arg(long)]
    no_sandbox: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    stealth_args: Option<bool>,
    #[arg(long, visible_alias = "proxy-server", conflicts_with = "proxy_env")]
    proxy: Option<String>,
    /// Read a proxy URL from this environment variable.
    #[arg(long)]
    proxy_env: Option<String>,
    #[arg(long, visible_alias = "proxy-bypass-list")]
    proxy_bypass: Option<String>,
    #[arg(long, visible_aliases = ["timezone-id", "fingerprint-timezone"])]
    timezone: Option<String>,
    #[arg(long, visible_aliases = ["lang", "fingerprint-locale"])]
    locale: Option<String>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    geoip: Option<bool>,
    #[arg(
        long = "extension",
        visible_alias = "extension-path",
        value_name = "DIRECTORY"
    )]
    extensions: Vec<PathBuf>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    start_maximized: Option<bool>,
    /// Repeat for engine arguments, or put them after --.
    #[arg(long = "arg", allow_hyphen_values = true)]
    args: Vec<String>,
    #[arg(last = true, value_name = "BROWSER_ARGUMENTS")]
    trailing_args: Vec<String>,
    #[arg(long, visible_alias = "fingerprint-seed", value_name = "SEED|off")]
    fingerprint: Option<String>,
    #[arg(long)]
    fingerprint_platform: Option<String>,
    #[arg(long)]
    fingerprint_gpu_vendor: Option<String>,
    #[arg(long)]
    fingerprint_hardware_concurrency: Option<u32>,
    #[arg(long)]
    fingerprint_device_memory: Option<f64>,
    #[arg(long)]
    fingerprint_screen_width: Option<u32>,
    #[arg(long)]
    fingerprint_screen_height: Option<u32>,
    #[arg(long)]
    fingerprint_platform_version: Option<String>,
    #[arg(long, value_name = "MIB")]
    fingerprint_storage_quota: Option<u64>,
    #[arg(long)]
    fingerprint_taskbar_height: Option<u32>,
    #[arg(long)]
    fingerprint_webrtc_ip: Option<String>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    fingerprint_noise: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    fingerprint_allow_3p_cookies: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    fingerprint_sapi_voices: Option<bool>,
    #[arg(long)]
    fingerprint_max_touch_points: Option<u32>,
    #[arg(long)]
    fingerprint_search_engine: Option<String>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    fingerprint_transparent_proxy: Option<bool>,
    #[arg(long)]
    fingerprint_transparent_proxy_dns: Option<String>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    fingerprint_portable_cookies: Option<bool>,
    #[arg(long)]
    enable_blink_features: Option<String>,
    #[arg(long, value_parser = ["auto", "direct", "proxy"], conflicts_with = "license_through_proxy")]
    license_route: Option<String>,
    #[arg(long)]
    license_through_proxy: bool,
    /// Read a license key from an environment variable without putting it in argv.
    #[arg(long)]
    license_key_env: Option<String>,
    #[arg(long)]
    license_key_file: Option<PathBuf>,
    #[arg(long)]
    cache_dir: Option<PathBuf>,
    /// JSON object of string or null values replacing the child environment.
    #[arg(long)]
    env_file: Option<PathBuf>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    widevine: Option<bool>,
    #[arg(long)]
    widevine_cdm: Option<PathBuf>,
    #[arg(long, value_name = "WIDTHxHEIGHT", conflicts_with = "no_viewport")]
    viewport: Option<String>,
    #[arg(long)]
    no_viewport: bool,
    #[arg(long, value_name = "WIDTHxHEIGHT")]
    screen: Option<String>,
    #[arg(long)]
    user_agent: Option<String>,
    #[arg(long)]
    color_scheme: Option<String>,
    #[arg(long)]
    device_scale_factor: Option<f64>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    mobile: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    touch: Option<bool>,
    #[arg(long)]
    reduced_motion: Option<String>,
    #[arg(long)]
    forced_colors: Option<String>,
    #[arg(long)]
    contrast: Option<String>,
    #[arg(long = "permission")]
    permissions: Vec<String>,
    #[arg(long = "header", value_name = "NAME:VALUE")]
    headers: Vec<String>,
    #[arg(long)]
    storage_state: Option<PathBuf>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    accept_downloads: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    offline: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    java_script_enabled: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    ignore_https_errors: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    bypass_csp: Option<bool>,
    #[arg(long, value_parser = ["allow", "block"])]
    service_workers: Option<String>,
    #[arg(long)]
    base_url: Option<String>,
    #[arg(long, value_name = "LATITUDE,LONGITUDE[,ACCURACY]")]
    geolocation: Option<String>,
    #[arg(long, requires = "http_password_env")]
    http_username_env: Option<String>,
    #[arg(long, requires = "http_username_env")]
    http_password_env: Option<String>,
    #[arg(long, requires = "http_username_env")]
    http_origin: Option<String>,
}

fn dimensions(value: &str) -> Result<Viewport> {
    let (width, height) = value
        .split_once(['x', 'X'])
        .ok_or("dimensions must use WIDTHxHEIGHT")?;
    Ok(Viewport {
        width: width.parse().map_err(|_| "invalid dimension width")?,
        height: height.parse().map_err(|_| "invalid dimension height")?,
    })
}

impl LaunchOverrides {
    async fn apply(self, options: &mut LaunchOptions) -> Result<()> {
        macro_rules! set {
            ($target:expr, $source:expr) => {
                if let Some(value) = $source {
                    $target = value;
                }
            };
        }
        macro_rules! some {
            ($target:expr, $source:expr) => {
                if let Some(value) = $source {
                    $target = Some(value);
                }
            };
        }
        set!(options.headless, self.headless);
        if self.headed {
            options.headless = false;
        }
        if self.no_sandbox {
            options.sandbox = false;
        }
        set!(options.stealth_args, self.stealth_args);
        set!(options.geoip, self.geoip);
        set!(options.start_maximized, self.start_maximized);
        some!(options.timezone, self.timezone);
        some!(options.locale, self.locale);
        let proxy = match self.proxy_env {
            Some(name) => {
                Some(std::env::var(name).map_err(|_| "proxy environment variable is unavailable")?)
            }
            None => self.proxy,
        };
        if let Some(proxy) = proxy {
            options.proxy = Some(ProxyConfig::parse(&proxy)?);
        }
        if let Some(bypass) = self.proxy_bypass {
            options
                .proxy
                .as_mut()
                .ok_or("proxy bypass requires a proxy")?
                .bypass = bypass;
        }
        options.extension_paths.extend(self.extensions);
        if let Some(seed) = self.fingerprint {
            options.args.push(format!("--fingerprint={seed}"));
        }
        let fingerprint = &mut options.fingerprint;
        some!(fingerprint.platform, self.fingerprint_platform);
        some!(fingerprint.gpu_vendor, self.fingerprint_gpu_vendor);
        some!(
            fingerprint.hardware_concurrency,
            self.fingerprint_hardware_concurrency
        );
        some!(fingerprint.device_memory, self.fingerprint_device_memory);
        some!(fingerprint.screen_width, self.fingerprint_screen_width);
        some!(fingerprint.screen_height, self.fingerprint_screen_height);
        some!(
            fingerprint.platform_version,
            self.fingerprint_platform_version
        );
        some!(fingerprint.storage_quota_mb, self.fingerprint_storage_quota);
        some!(fingerprint.taskbar_height, self.fingerprint_taskbar_height);
        some!(fingerprint.webrtc_ip, self.fingerprint_webrtc_ip);
        some!(fingerprint.noise, self.fingerprint_noise);
        some!(fingerprint.sapi_voices, self.fingerprint_sapi_voices);
        some!(
            fingerprint.max_touch_points,
            self.fingerprint_max_touch_points
        );
        some!(fingerprint.search_engine, self.fingerprint_search_engine);
        some!(
            fingerprint.transparent_proxy_dns,
            self.fingerprint_transparent_proxy_dns
        );
        set!(
            fingerprint.allow_third_party_cookies,
            self.fingerprint_allow_3p_cookies
        );
        set!(
            fingerprint.transparent_proxy,
            self.fingerprint_transparent_proxy
        );
        set!(
            fingerprint.portable_cookies,
            self.fingerprint_portable_cookies
        );
        if let Some(value) = self.enable_blink_features {
            options
                .args
                .push(format!("--enable-blink-features={value}"));
        }
        if let Some(route) = self.license_route {
            options.args.push(format!("--license-route={route}"));
        }
        if self.license_through_proxy {
            options.args.push("--license-through-proxy".into());
        }
        options.args.extend(self.args);
        options.args.extend(self.trailing_args);
        let engine = &mut options.engine_options;
        if let Some(name) = self.license_key_env {
            engine.license_key = Some(
                std::env::var(name)
                    .map_err(|_| "license key environment variable is unavailable")?,
            );
        }
        some!(engine.license_key_file, self.license_key_file);
        some!(engine.cache_dir, self.cache_dir);
        some!(engine.widevine, self.widevine);
        some!(engine.widevine_cdm, self.widevine_cdm);
        if let Some(path) = self.env_file {
            engine.env = Some(
                serde_json::from_slice(&tokio::fs::read(path).await?).map_err(
                    |_| "environment file must contain an object of string or null values",
                )?,
            );
        }
        let context = &mut options.context;
        if let Some(viewport) = self.viewport {
            context.viewport = Some(dimensions(&viewport)?);
            context.no_viewport = false;
        }
        if self.no_viewport {
            context.no_viewport = true;
            context.viewport = None;
        }
        if let Some(screen) = self.screen {
            context.screen = Some(dimensions(&screen)?);
        }
        some!(context.user_agent, self.user_agent);
        some!(context.color_scheme, self.color_scheme);
        some!(context.device_scale_factor, self.device_scale_factor);
        some!(context.reduced_motion, self.reduced_motion);
        some!(context.forced_colors, self.forced_colors);
        some!(context.contrast, self.contrast);
        some!(context.service_workers, self.service_workers);
        some!(context.base_url, self.base_url);
        some!(context.accept_downloads, self.accept_downloads);
        set!(context.is_mobile, self.mobile);
        set!(context.has_touch, self.touch);
        set!(context.offline, self.offline);
        some!(context.java_script_enabled, self.java_script_enabled);
        set!(context.ignore_https_errors, self.ignore_https_errors);
        set!(context.bypass_csp, self.bypass_csp);
        context.permissions.extend(self.permissions);
        for header in self.headers {
            let (name, value) = header
                .split_once(':')
                .ok_or("header must use NAME:VALUE syntax")?;
            context
                .extra_http_headers
                .insert(name.trim().into(), value.trim().into());
        }
        if let Some(path) = self.storage_state {
            context.storage_state = Some(Value::String(
                path.to_str()
                    .ok_or("storage state path must be UTF-8")?
                    .into(),
            ));
        }
        if let Some(value) = self.geolocation {
            let values = value
                .split(',')
                .map(str::parse::<f64>)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|_| "invalid geolocation coordinates")?;
            if !(2..=3).contains(&values.len()) {
                return Err("geolocation needs latitude, longitude and optional accuracy".into());
            }
            context.geolocation = Some(noxviola_cloak::config::Geolocation {
                latitude: values[0],
                longitude: values[1],
                accuracy: values.get(2).copied().unwrap_or(1.0),
            });
        }
        if let (Some(username), Some(password)) = (self.http_username_env, self.http_password_env) {
            context.http_credentials = Some(noxviola_cloak::config::HttpCredentials {
                username: std::env::var(username)
                    .map_err(|_| "HTTP username environment variable is unavailable")?,
                password: std::env::var(password)
                    .map_err(|_| "HTTP password environment variable is unavailable")?,
                origin: self.http_origin,
                send: Default::default(),
            });
        }
        Ok(())
    }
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
        Commands::Compat(args) => {
            if let Some(status) = noxviola_cloak::compat::run_cli(args).await?
                && !status.success()
            {
                std::process::exit(status.code().unwrap_or(1));
            }
        }
        Commands::Plan {
            config,
            profile,
            launch,
        } => {
            let mut options = match config {
                Some(path) => read_options(&path).await?,
                None => LaunchOptions::default(),
            };
            launch.apply(&mut options).await?;
            let lease = profile.map(ProfileLease::acquire).transpose()?;
            let seed = lease
                .as_ref()
                .map(|lease| lease.seed(options.fingerprint_seed, options.needs_persistent_seed()))
                .transpose()?
                .flatten();
            let plan = options.prepare(seed, None)?;
            print_json(
                &json!({"ok":true,"headless":plan.headless,"arguments":plan.args,"fingerprint_seed":plan.fingerprint_seed,"timezone":plan.timezone,"locale":plan.locale,"extensions":plan.extension_paths,"proxy":plan.proxy.as_ref().map(|p|json!({"endpoint":p.server,"authenticated":p.has_credentials(),"bypass":p.bypass})),"context":{"viewport":plan.context.viewport,"no_viewport":plan.context.no_viewport,"screen":plan.context.screen,"header_count":plan.context.extra_http_headers.len(),"storage_state_supplied":plan.context.storage_state.is_some(),"bypass_csp":plan.context.bypass_csp,"service_workers":plan.context.service_workers,"http_credentials_supplied":plan.context.http_credentials.is_some()},"engine_options":{"license_key_supplied":options.engine_options.license_key.is_some(),"license_key_file_supplied":options.engine_options.license_key_file.is_some(),"environment_replaced":options.engine_options.env.is_some(),"widevine":options.engine_options.widevine,"widevine_cdm_supplied":options.engine_options.widevine_cdm.is_some()},"engine_requirements":plan.engine_requirements,"launched":false,"source_patch_parity_verified":false}),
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
            args.launch.apply(&mut template.options).await?;
            let mut options = noxviola_cloak::server::ServeOptions::new(template);
            options.bind = args.bind;
            options.max_sessions = args.max_sessions;
            options.max_in_flight_commands = args.max_in_flight_commands;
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
        Commands::Info {
            executable,
            engine: kind,
            config,
            geoip_database,
            quick,
            json: _,
            launch,
        } => {
            let mut options = match config {
                Some(path) => read_options(&path).await?,
                None => LaunchOptions::default(),
            };
            launch.apply(&mut options).await?;
            let compatibility = engine::inspect(
                &options.engine_options,
                executable.as_deref().unwrap_or(Path::new("")),
                matches!(kind, Engine::CloakChromium),
            )?;
            let geoip = if options.geoip || options.proxy.is_some() {
                let ip =
                    noxviola_cloak::geoip::resolve_proxy_exit_ip(options.proxy.as_ref()).await?;
                if let Some(database) = geoip_database {
                    let geo = tokio::task::spawn_blocking(move || {
                        noxviola_cloak::geoip::lookup_database(&database, ip)
                    })
                    .await??;
                    json!({"exit_ip":ip,"timezone":geo.timezone,"locale":geo.locale,"database_configured":true})
                } else {
                    json!({"exit_ip":ip,"timezone":null,"locale":null,"database_configured":false})
                }
            } else {
                Value::Null
            };
            let executable = executable
                .map(|path| {
                    artifact::sha256_file(&path).map(|hash| json!({"path":path,"sha256":hash}))
                })
                .transpose()?;
            print_json(
                &json!({"ok":true,"version":env!("CARGO_PKG_VERSION"),"os":std::env::consts::OS,"arch":std::env::consts::ARCH,"implementation_language":"Rust","external_engine":executable,"engine_compatibility":compatibility,"geoip":geoip,"launch":{"tested":false,"quick_requested":quick},"public_fingerprint_flags":noxviola_cloak::config::FINGERPRINT_FLAGS,"background_polling":false,"full_literal_parity":false}),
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
    args.launch.apply(&mut request.options).await?;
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
