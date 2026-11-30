use noxviola_cloak::{
    config::{ContextOptions, FingerprintSeed, GeoLocation, LaunchOptions, ProxyConfig, Viewport},
    profile::{PROFILE_LOCK_FILE, PROFILE_SEED_FILE, ProfileError, ProfileLease},
};
use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::{Arc, Barrier},
};

fn owned_root() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().expect("temporary profile root");
    let canonical = directory
        .path()
        .canonicalize()
        .expect("canonical temporary root");
    (directory, canonical)
}

fn seed(number: u32) -> FingerprintSeed {
    FingerprintSeed::new(number).unwrap()
}

fn unmodified_options() -> LaunchOptions {
    LaunchOptions {
        fingerprint_seed: Some(seed(45_678)),
        ..Default::default()
    }
}

#[test]
fn proxy_roundtrip_decodes_auth_exactly_once_and_never_leaks_to_debug_or_argv() {
    let proxy =
        ProxyConfig::parse("socks5://alice%40site:p%2B%3D%25%40%3A%2Fword@127.0.0.1:1080").unwrap();
    assert_eq!(proxy.server, "socks5://127.0.0.1:1080");
    assert_eq!(proxy.username.as_deref(), Some("alice@site"));
    assert_eq!(proxy.password.as_deref(), Some("p+=%@:/word"));
    assert_eq!(
        proxy.authenticated_url().unwrap().username(),
        "alice%40site"
    );
    let debug = format!("{proxy:?}");
    assert!(!debug.contains("alice"));
    assert!(!debug.contains("p+=%@:/word"));
    let options = LaunchOptions {
        proxy: Some(proxy.clone()),
        ..unmodified_options()
    };
    let prepared = options.prepare(None, None).unwrap();
    assert!(prepared.args.iter().all(|arg| !arg.contains("alice")
        && !arg.contains("word")
        && !arg.contains("proxy-server")));
    assert_eq!(prepared.proxy, Some(proxy.clone()));
    let roundtrip: ProxyConfig =
        serde_json::from_value(serde_json::to_value(proxy.clone()).unwrap()).unwrap();
    assert_eq!(roundtrip, proxy);
}

#[test]
fn proxy_json_accepts_url_or_dictionary_and_explicit_auth_has_priority() {
    let string: ProxyConfig = serde_json::from_str("\"proxy.example:8080\"").unwrap();
    assert_eq!(string.server, "http://proxy.example:8080");
    let object: ProxyConfig = serde_json::from_str(r#"{"server":"http://old:old@proxy.example:8080","username":"new","password":"new+=@","bypass":"localhost,.example.org"}"#).unwrap();
    assert_eq!(object.username.as_deref(), Some("new"));
    assert_eq!(object.password.as_deref(), Some("new+=@"));
    assert_eq!(object.bypass, "localhost,.example.org");
    assert_eq!(object.server, "http://proxy.example:8080");
}

#[test]
fn proxy_handles_ipv6_and_present_but_empty_credentials() {
    let proxy = ProxyConfig::parse("https://user:@[::1]:8443").unwrap();
    assert_eq!(proxy.server, "https://[::1]:8443");
    assert_eq!(proxy.password.as_deref(), Some(""));
    assert!(proxy.has_credentials());
    let empty = ProxyConfig::parse("socks5h://:@localhost:1080").unwrap();
    assert_eq!(empty.username.as_deref(), Some(""));
    assert_eq!(empty.password.as_deref(), Some(""));
    assert!(empty.is_socks());
}

#[test]
fn proxy_rejects_ambiguous_or_injectable_endpoints_without_echoing_secrets() {
    for url in [
        "",
        " http://proxy",
        "ftp://proxy",
        "http://proxy:0",
        "http://proxy/path",
        "http://proxy?secret=password",
        "http://bad%ZZ:password@proxy",
        "http://user:%0d%0aInjected@proxy",
        "http://user:%ff@proxy",
    ] {
        let error = ProxyConfig::parse(url).unwrap_err().to_string();
        assert!(
            !error.contains("password"),
            "error exposed supplied credential: {error}"
        );
        assert!(!error.contains("Injected"));
    }
}

#[test]
fn proxy_debug_remains_redacted_when_public_fields_are_constructed_manually() {
    let proxy = ProxyConfig {
        server: "https://private-user:private-password@proxy".to_owned(),
        username: None,
        password: None,
        bypass: String::new(),
    };
    let debug = format!("{proxy:?}");
    assert!(!debug.contains("private-"));
    assert_eq!(
        proxy.normalized().unwrap().password.as_deref(),
        Some("private-password")
    );
}

#[test]
fn argument_precedence_and_duplicate_keys_match_the_explicit_contract() {
    let options = LaunchOptions {
        args: vec![
            "--fingerprint=22222".into(),
            "--fingerprint=33333".into(),
            "--fingerprint-timezone=Europe/Berlin".into(),
            "--lang=de-DE".into(),
            "--window-size=1200,700".into(),
        ],
        timezone: Some("America/Denver".into()),
        timezone_id: Some("Asia/Tokyo".into()),
        locale: Some("en-US,el-GR".into()),
        ..unmodified_options()
    };
    let result = options.prepare(Some(seed(12345)), None).unwrap();
    assert_eq!(result.fingerprint_seed, Some(seed(33333)));
    assert_eq!(
        result
            .args
            .iter()
            .filter(|arg| arg.starts_with("--fingerprint="))
            .count(),
        1
    );
    assert!(result.args.contains(&"--fingerprint=33333".to_owned()));
    assert!(
        result
            .args
            .contains(&"--fingerprint-timezone=America/Denver".to_owned())
    );
    assert!(result.args.contains(&"--lang=en-US,el-GR".to_owned()));
    assert!(
        result
            .args
            .contains(&"--fingerprint-locale=en-US,el-GR".to_owned())
    );
    assert!(!result.args.contains(&"--start-maximized".to_owned()));
}

#[test]
fn geoip_fills_only_missing_fields_and_reuses_the_proxy_exit_ip() {
    let options = LaunchOptions {
        geoip: true,
        args: vec!["--fingerprint-timezone=Asia/Tokyo".into()],
        proxy: Some(ProxyConfig::parse("http://127.0.0.1:8080").unwrap()),
        ..unmodified_options()
    };
    let geo = GeoLocation {
        timezone: Some("Europe/Berlin".into()),
        locale: Some("de-DE".into()),
        exit_ip: Some("203.0.113.8".parse().unwrap()),
    };
    let result = options.prepare(None, Some(&geo)).unwrap();
    assert_eq!(result.timezone.as_deref(), Some("Asia/Tokyo"));
    assert_eq!(result.locale.as_deref(), Some("de-DE"));
    assert!(
        result
            .args
            .contains(&"--fingerprint-webrtc-ip=203.0.113.8".to_owned())
    );
    assert!(options.prepare(None, None).is_err());
}

#[test]
fn raw_explicit_locale_and_timezone_survive_missing_geoip_data() {
    let options = LaunchOptions {
        geoip: true,
        args: vec![
            "--lang=fr-FR".into(),
            "--fingerprint-timezone=Europe/Paris".into(),
        ],
        ..unmodified_options()
    };
    let prepared = options.prepare(None, None).unwrap();
    assert_eq!(prepared.locale.as_deref(), Some("fr-FR"));
    assert_eq!(prepared.timezone.as_deref(), Some("Europe/Paris"));
}

#[test]
fn automatic_webrtc_requires_a_resolved_proxy_ip_and_explicit_ip_wins() {
    let mut options = LaunchOptions {
        args: vec!["--fingerprint-webrtc-ip=auto".into()],
        ..unmodified_options()
    };
    assert!(options.prepare(None, None).is_err());
    options.proxy = Some(ProxyConfig::parse("http://127.0.0.1:8080").unwrap());
    assert!(options.prepare(None, None).is_err());
    let geo = GeoLocation {
        exit_ip: Some("2001:db8::1234".parse().unwrap()),
        ..Default::default()
    };
    assert!(
        options
            .prepare(None, Some(&geo))
            .unwrap()
            .args
            .contains(&"--fingerprint-webrtc-ip=2001:db8::1234".to_owned())
    );
    options.args = vec!["--fingerprint-webrtc-ip=192.0.2.15".into()];
    assert!(
        options
            .prepare(None, Some(&geo))
            .unwrap()
            .args
            .contains(&"--fingerprint-webrtc-ip=192.0.2.15".to_owned())
    );
}

#[test]
fn no_stealth_and_off_modes_leave_identity_and_native_screen_unmodified() {
    let no_stealth = LaunchOptions {
        stealth_args: false,
        ..Default::default()
    };
    assert!(!no_stealth.needs_persistent_seed());
    let prepared = no_stealth.prepare(Some(seed(34567)), None).unwrap();
    assert_eq!(prepared.fingerprint_seed, None);
    assert!(prepared.engine_requirements.is_empty());
    assert!(prepared.context.no_viewport);
    assert!(
        !prepared
            .args
            .iter()
            .any(|arg| arg.starts_with("--fingerprint"))
    );
    for off in ["off", "false", "0", "disable", "disabled"] {
        let options = LaunchOptions {
            args: vec![format!("--fingerprint={off}")],
            ..Default::default()
        };
        assert!(!options.needs_persistent_seed());
        let prepared = options.prepare(Some(seed(34567)), None).unwrap();
        assert_eq!(prepared.fingerprint_seed, None);
        assert!(
            !prepared
                .args
                .iter()
                .any(|arg| arg.starts_with("--fingerprint-platform"))
        );
    }
}

#[test]
fn explicit_no_viewport_wins_over_emulated_viewport() {
    let options = LaunchOptions {
        context: ContextOptions {
            viewport: Some(Viewport {
                width: 1440,
                height: 900,
            }),
            no_viewport: true,
            ..Default::default()
        },
        ..unmodified_options()
    };
    let prepared = options.prepare(None, None).unwrap();
    assert!(prepared.context.no_viewport);
    assert_eq!(prepared.context.viewport, None);
}

#[test]
fn timezone_locale_and_context_validation_reject_invalid_values() {
    for timezone in ["Mars/Olympus", "", "America/Denver\n--no-sandbox"] {
        let options = LaunchOptions {
            timezone: Some(timezone.into()),
            ..unmodified_options()
        };
        assert!(options.prepare(None, None).is_err());
    }
    for locale in ["", "en_US", "en--US", "en-US,", "en-US\r\nHeader: value"] {
        let options = LaunchOptions {
            locale: Some(locale.into()),
            ..unmodified_options()
        };
        assert!(options.prepare(None, None).is_err());
    }
    let mut options = unmodified_options();
    options.context.viewport = Some(Viewport {
        width: 0,
        height: 1080,
    });
    assert!(options.prepare(None, None).is_err());
    options.context.viewport = None;
    options.context.device_scale_factor = Some(f64::NAN);
    assert!(options.prepare(None, None).is_err());
    options.context.device_scale_factor = None;
    options
        .context
        .extra_http_headers
        .insert("Authorization".into(), "safe\r\nInjected: true".into());
    assert!(options.prepare(None, None).is_err());
}

#[test]
fn managed_arguments_cannot_override_isolation_or_expose_proxy_auth() {
    for arg in [
        "--user-data-dir=/other",
        "--profile-directory=Default",
        "--remote-debugging-port=9222",
        "--remote-debugging-address=0.0.0.0",
        "--proxy-server=http://secret:password@proxy",
        "--proxy-bypass-list=*",
    ] {
        let options = LaunchOptions {
            args: vec![arg.into()],
            ..unmodified_options()
        };
        let error = options.prepare(None, None).unwrap_err().to_string();
        assert!(!error.contains("secret"));
        assert!(!error.contains("password"));
    }
}

#[test]
fn unknown_context_options_survive_roundtrip_for_explicit_backend_rejection() {
    let options: LaunchOptions = serde_json::from_str(
        r#"{"context":{"service_workers":"block","record_har_path":"capture.har"}}"#,
    )
    .unwrap();
    assert_eq!(options.context.service_workers.as_deref(), Some("block"));
    assert!(!options.context.extra.contains_key("service_workers"));
    assert_eq!(
        serde_json::to_value(&options).unwrap()["context"]["record_har_path"],
        "capture.har"
    );
}

#[test]
fn typed_fingerprint_surface_renders_every_documented_switch_and_raw_args_win() {
    use noxviola_cloak::config::{FINGERPRINT_FLAGS, FingerprintOptions};
    let fingerprint = FingerprintOptions {
        enabled: Some(true),
        platform: Some("macos".into()),
        gpu_vendor: Some("Intel".into()),
        hardware_concurrency: Some(12),
        device_memory: Some(8.0),
        screen_width: Some(2560),
        screen_height: Some(1440),
        platform_version: Some("14.0.0".into()),
        storage_quota_mb: Some(10_240),
        taskbar_height: Some(0),
        webrtc_ip: Some("1.1.1.1".into()),
        noise: Some(false),
        allow_third_party_cookies: true,
        sapi_voices: Some(false),
        max_touch_points: Some(0),
        search_engine: Some("duckduckgo".into()),
        transparent_proxy: true,
        transparent_proxy_dns: Some("local".into()),
        portable_cookies: true,
    };
    let options = LaunchOptions {
        fingerprint: fingerprint.clone(),
        args: vec!["--fingerprint-gpu-vendor=NVIDIA".into()],
        timezone: Some("Europe/Berlin".into()),
        locale: Some("de-DE,en-US".into()),
        proxy: Some(ProxyConfig::parse("http://localhost:1080").unwrap()),
        ..unmodified_options()
    };
    let prepared = options.prepare(None, None).unwrap();
    for flag in FINGERPRINT_FLAGS {
        assert!(
            prepared
                .args
                .iter()
                .any(|arg| arg.split('=').next() == Some(flag.name)),
            "{} is absent",
            flag.name
        );
        assert!(
            prepared
                .engine_requirements
                .iter()
                .any(|requirement| requirement == flag.name.trim_start_matches("--"))
        );
    }
    assert!(
        prepared
            .args
            .contains(&"--fingerprint-gpu-vendor=NVIDIA".into())
    );
    assert!(
        !prepared
            .args
            .contains(&"--fingerprint-gpu-vendor=Intel".into())
    );
    assert!(prepared.args.contains(&"--fingerprint-noise=false".into()));
    assert!(
        prepared
            .args
            .contains(&"--fingerprint-taskbar-height=0".into())
    );
    assert_eq!(
        serde_json::from_value::<FingerprintOptions>(serde_json::to_value(&fingerprint).unwrap())
            .unwrap(),
        fingerprint
    );
}

#[test]
fn typed_fingerprint_switch_preserves_seed_precedence_and_ephemeral_behavior() {
    use noxviola_cloak::config::FingerprintOptions;
    let mut options = LaunchOptions {
        fingerprint: FingerprintOptions {
            enabled: Some(false),
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(!options.needs_persistent_seed());
    let prepared = options.prepare(Some(seed(12345)), None).unwrap();
    assert_eq!(prepared.fingerprint_seed, None);
    assert!(prepared.args.contains(&"--fingerprint=off".into()));
    assert!(
        !prepared
            .args
            .iter()
            .any(|arg| arg.starts_with("--fingerprint-platform="))
    );
    options.args.push("--fingerprint=32123".into());
    assert_eq!(
        options.prepare(None, None).unwrap().fingerprint_seed,
        Some(seed(32123))
    );
    options.args.clear();
    options.stealth_args = false;
    options.fingerprint.enabled = Some(true);
    assert!(options.needs_persistent_seed());
    assert!(
        options
            .prepare(Some(seed(54321)), None)
            .unwrap()
            .args
            .contains(&"--fingerprint=54321".into())
    );
    let first = options
        .prepare(None, None)
        .unwrap()
        .fingerprint_seed
        .unwrap();
    assert!((10_000..=99_999).contains(&first.value()));
}

#[test]
fn typed_fingerprint_values_validate_without_discarding_zero_touch_or_taskbar() {
    use noxviola_cloak::config::FingerprintOptions;
    for value in [
        serde_json::json!({"screen_width":0}),
        serde_json::json!({"hardware_concurrency":0}),
        serde_json::json!({"device_memory":-1}),
        serde_json::json!({"webrtc_ip":"not-an-ip"}),
        serde_json::json!({"transparent_proxy_dns":"http://dns.example/query"}),
        serde_json::json!({"search_engine":"https://private:secret@search.example/"}),
    ] {
        let options: FingerprintOptions = serde_json::from_value(value).unwrap();
        let error = options.args().unwrap_err().to_string();
        assert!(!error.contains("secret"));
    }
    let options: FingerprintOptions = serde_json::from_value(serde_json::json!({
        "taskbarHeight":0,"maxTouchPoints":0,"noise":false,
        "searchEngine":"https://search.example/?q={searchTerms}",
        "transparentProxyDns":"https://dns.example/dns-query"
    }))
    .unwrap();
    assert!(options.args().is_ok());
}

#[test]
fn explicit_context_geometry_suppresses_only_automatic_maximization() {
    let mut options = unmodified_options();
    assert!(
        options
            .prepare(None, None)
            .unwrap()
            .args
            .contains(&"--start-maximized".into())
    );
    options.context.viewport = Some(Viewport {
        width: 1024,
        height: 768,
    });
    assert!(
        !options
            .prepare(None, None)
            .unwrap()
            .args
            .contains(&"--start-maximized".into())
    );
    options.args.push("--start-maximized".into());
    assert!(
        options
            .prepare(None, None)
            .unwrap()
            .args
            .contains(&"--start-maximized".into())
    );
    options.args.clear();
    options.context.viewport = None;
    options.context.no_viewport = true;
    assert!(
        !options
            .prepare(None, None)
            .unwrap()
            .args
            .contains(&"--start-maximized".into())
    );
}

#[test]
fn context_aliases_and_http_credentials_retain_actual_settings_and_redact_debug() {
    use noxviola_cloak::config::{HttpCredentials, HttpCredentialsSend};
    let context: ContextOptions = serde_json::from_value(serde_json::json!({
        "userAgent":"test browser", "viewport":{"width":800,"height":600},
        "screen":{"width":1920,"height":1080}, "colorScheme":"dark", "contrast":"more",
        "httpCredentials":{"username":"private-user","password":"private-password","origin":"https://example.org:443","send":"always"},
        "bypassCSP":true, "serviceWorkers":"block", "javaScriptEnabled":false,
        "ignoreHTTPSErrors":true, "acceptDownloads":false, "deviceScaleFactor":2.0,
        "isMobile":true, "hasTouch":true, "reducedMotion":"reduce", "forcedColors":"active",
        "extraHTTPHeaders":{"X-Test":"fixture"}, "baseURL":"https://example.org/"
    })).unwrap();
    context.validate().unwrap();
    assert!(context.extra.is_empty());
    assert!(context.bypass_csp);
    assert_eq!(context.service_workers.as_deref(), Some("block"));
    assert_eq!(
        context.http_credentials.as_ref().unwrap().send,
        HttpCredentialsSend::Always
    );
    assert!(!format!("{context:?}").contains("private-"));
    let credentials = context.http_credentials.unwrap();
    assert!(credentials.matches_origin("https://example.org/private/page?q=1"));
    assert!(!credentials.matches_origin("https://example.org:8443/private"));
    assert!(!credentials.matches_origin("https://example.org.evil.test/"));
    assert!(!credentials.matches_origin("http://example.org/"));
    assert!(!credentials.matches_origin("data:text/plain,hello"));
    for origin in [
        "https://user:password@example.org",
        "https://example.org/path",
        "https://example.org/?x=1",
        "file:///tmp/auth",
    ] {
        let invalid = HttpCredentials {
            origin: Some(origin.into()),
            ..credentials.clone()
        };
        assert!(invalid.validate().is_err());
    }
}

#[test]
fn context_new_controls_reject_invalid_requests_instead_of_dropping_them() {
    for value in [
        serde_json::json!({"service_workers":"unknown"}),
        serde_json::json!({"contrast":"invalid"}),
        serde_json::json!({"screen":{"width":1920,"height":1080}}),
        serde_json::json!({"viewport":{"width":800,"height":600},"screen":{"width":0,"height":1080}}),
        serde_json::json!({"http_credentials":{"username":"a:b","password":"secret","send":"always"}}),
    ] {
        let options: ContextOptions = serde_json::from_value(value).unwrap();
        assert!(options.validate().is_err());
    }
    let digest: ContextOptions = serde_json::from_value(serde_json::json!({
        "http_credentials":{"username":"domain:account","password":"secret","send":"unauthorized"}
    }))
    .unwrap();
    digest.validate().unwrap();
}

#[test]
fn engine_settings_export_intentionally_but_debug_and_validation_never_echo_secrets() {
    use noxviola_cloak::config::EngineOptions;
    let engine: EngineOptions = serde_json::from_value(serde_json::json!({
        "licenseKey":"private-license-token", "licenseKeyFile":"private-file-path",
        "env":{"PRIVATE_TOKEN":"private-env-value","REMOVED":null},
        "widevine":true, "widevineCdm":"private-cdm-path", "cacheDir":"private-cache-path"
    }))
    .unwrap();
    engine.validate().unwrap();
    assert!(!format!("{engine:?}").contains("private-"));
    assert!(
        serde_json::to_string(&engine)
            .unwrap()
            .contains("private-license-token")
    );
    let options = LaunchOptions {
        engine_options: engine,
        ..unmodified_options()
    };
    assert!(
        options
            .prepare(None, None)
            .unwrap()
            .args
            .iter()
            .all(|arg| !arg.contains("private-"))
    );
    for value in [
        serde_json::json!({"license_key":"private-secret\n"}),
        serde_json::json!({"env":{"BAD=NAME":"private-secret"}}),
        serde_json::json!({"env":{"":"private-secret"}}),
        serde_json::json!({"env":{"TOKEN":"private-secret\u{0000}"}}),
    ] {
        let engine: EngineOptions = serde_json::from_value(value).unwrap();
        assert!(
            !engine
                .validate()
                .unwrap_err()
                .to_string()
                .contains("private-secret")
        );
    }
}

#[test]
fn extension_validation_checks_manifest_and_deduplicates_canonical_paths() {
    let (_directory, root) = owned_root();
    fs::write(
        root.join("manifest.json"),
        r#"{"manifest_version":3,"name":"fixture","version":"1.0"}"#,
    )
    .unwrap();
    let options = LaunchOptions {
        extension_paths: vec![root.clone(), root.join(".")],
        ..unmodified_options()
    };
    let prepared = options.prepare(None, None).unwrap();
    assert_eq!(prepared.extension_paths.len(), 1);
    assert!(
        prepared
            .engine_requirements
            .contains(&"chrome-extensions".to_owned())
    );
    assert_eq!(
        prepared
            .args
            .iter()
            .filter(|arg| arg.starts_with("--load-extension="))
            .count(),
        1
    );
    fs::write(root.join("manifest.json"), r#"{"manifest_version":3}"#).unwrap();
    assert!(options.prepare(None, None).is_err());
}

#[test]
fn fingerprint_configuration_is_an_explicit_engine_requirement() {
    let prepared = unmodified_options().prepare(None, None).unwrap();
    assert!(
        prepared
            .engine_requirements
            .contains(&"fingerprint".to_owned())
    );
    assert!(
        prepared
            .engine_requirements
            .contains(&"fingerprint-platform".to_owned())
    );
    assert!(!prepared.args.contains(&"--no-sandbox".to_owned()));
}

#[test]
fn persistent_seed_is_stable_across_lease_close_and_restart() {
    let (_directory, root) = owned_root();
    let first = {
        let lease = ProfileLease::under_root(&root, "personal").unwrap();
        let seed = lease.seed(None, true).unwrap().unwrap();
        assert!((10_000..=99_999).contains(&seed.value()));
        assert_eq!(
            fs::read(lease.path().join(PROFILE_SEED_FILE)).unwrap(),
            format!("{seed}\n").as_bytes()
        );
        seed
    };
    let reopened = ProfileLease::under_root(&root, "personal").unwrap();
    assert_eq!(reopened.seed(None, true).unwrap(), Some(first));
    assert!(reopened.path().join(PROFILE_LOCK_FILE).exists());
}

#[cfg(windows)]
#[test]
fn windows_verbatim_and_standard_roots_share_one_profile_identity_and_lock() {
    use std::{
        ffi::OsString,
        path::{Component, Prefix},
    };
    let (_directory, root) = owned_root();
    let mut components = root.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        panic!("Windows canonical root must have a volume prefix: {root:?}");
    };
    let mut standard = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => PathBuf::from(format!("{}:", char::from(drive))),
        Prefix::VerbatimUNC(server, share) => {
            let mut prefix = OsString::from(r"\\");
            prefix.push(server);
            prefix.push(r"\");
            prefix.push(share);
            PathBuf::from(prefix)
        }
        kind => panic!("expected a canonical disk or UNC root, got {kind:?}"),
    };
    for component in components {
        standard.push(component.as_os_str());
    }
    assert!(standard.is_absolute());
    assert_eq!(standard.canonicalize().unwrap(), root);
    let lease = ProfileLease::under_root(root.join("profiles"), "shared").unwrap();
    let stored = lease.seed(None, true).unwrap();
    let data = lease.subdirectory("engine-data").unwrap();
    fs::write(data.join("session"), b"preserved").unwrap();
    let legacy_lock = lease.lock_compatibility_file("session.lock").unwrap();
    assert!(matches!(
        ProfileLease::under_root(standard.join("profiles"), "shared"),
        Err(ProfileError::Busy(_))
    ));
    drop(legacy_lock);
    drop(lease);
    let reopened = ProfileLease::under_root(standard.join("profiles"), "shared").unwrap();
    assert_eq!(reopened.seed(None, true).unwrap(), stored);
    assert_eq!(
        fs::read(
            reopened
                .subdirectory("engine-data")
                .unwrap()
                .join("session")
        )
        .unwrap(),
        b"preserved"
    );
}

#[test]
fn explicit_seed_and_disabled_fingerprints_preserve_profile_bytes() {
    let (_directory, root) = owned_root();
    let lease = ProfileLease::acquire(&root).unwrap();
    fs::write(root.join(PROFILE_SEED_FILE), b"corrupt-but-preserved").unwrap();
    assert_eq!(
        lease.seed(Some(seed(98765)), true).unwrap(),
        Some(seed(98765))
    );
    assert_eq!(lease.seed(None, false).unwrap(), None);
    assert_eq!(
        fs::read(root.join(PROFILE_SEED_FILE)).unwrap(),
        b"corrupt-but-preserved"
    );
}

#[test]
fn corrupt_seed_fails_visibly_without_deleting_or_replacing_identity() {
    let (_directory, root) = owned_root();
    let lease = ProfileLease::acquire(&root).unwrap();
    for bytes in [
        b"".as_slice(),
        b"0",
        b"9999",
        b"100000",
        b"12345extra",
        b"-12345",
        b"\xff12345",
    ] {
        fs::write(root.join(PROFILE_SEED_FILE), bytes).unwrap();
        assert!(matches!(
            lease.seed(None, true),
            Err(ProfileError::CorruptSeed(_))
        ));
        assert_eq!(fs::read(root.join(PROFILE_SEED_FILE)).unwrap(), bytes);
    }
}

#[test]
fn independent_profiles_use_distinct_files_and_are_concurrently_lockable() {
    let (_directory, root) = owned_root();
    let one = ProfileLease::under_root(&root, "work").unwrap();
    let two = ProfileLease::under_root(&root, "personal").unwrap();
    assert_ne!(one.path(), two.path());
    fs::write(one.path().join(PROFILE_SEED_FILE), b"12345\n").unwrap();
    fs::write(two.path().join(PROFILE_SEED_FILE), b"98765\n").unwrap();
    assert_eq!(one.seed(None, true).unwrap(), Some(seed(12345)));
    assert_eq!(two.seed(None, true).unwrap(), Some(seed(98765)));
    assert!(matches!(
        ProfileLease::acquire(one.path()),
        Err(ProfileError::Busy(_))
    ));
}

#[test]
fn compatibility_locks_report_contention_and_preserve_other_io_failures() {
    let (_directory, root) = owned_root();
    let lease = ProfileLease::acquire(&root).unwrap();
    let held = lease.lock_compatibility_file("session.lock").unwrap();
    assert!(matches!(
        lease.lock_compatibility_file("session.lock"),
        Err(ProfileError::Busy(path)) if path == root
    ));
    drop(held);
    let reopened = lease.lock_compatibility_file("session.lock").unwrap();
    fs::create_dir(root.join("directory-not-lock")).unwrap();
    assert!(matches!(
        lease.lock_compatibility_file("directory-not-lock"),
        Err(ProfileError::Io(_))
    ));
    drop(reopened);
}

#[test]
fn unsafe_names_and_parent_traversal_never_create_paths() {
    let (_directory, root) = owned_root();
    for name in [
        "",
        ".",
        "..",
        "../outside",
        "x/y",
        "x\\y",
        "C:evil",
        "CON",
        "nul.txt",
        "LPT1",
        "COM9.bin",
        "trailing.",
        " leading",
    ] {
        assert!(matches!(
            ProfileLease::under_root(&root, name),
            Err(ProfileError::UnsafePath(_))
        ));
    }
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    let inside = root.join("inside");
    fs::create_dir(&inside).unwrap();
    // Windows PathBuf::join normalizes parent components for verbatim paths.
    // Preserve the actual input under test instead of removing '..' before
    // acquire can inspect it. Both possible locations stay inside our temp root.
    let mut raw = inside.as_os_str().to_owned();
    raw.push(std::path::MAIN_SEPARATOR_STR);
    raw.push("..");
    raw.push(std::path::MAIN_SEPARATOR_STR);
    raw.push("outside");
    let traversal = PathBuf::from(raw);
    assert!(
        traversal
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    );
    assert!(matches!(
        ProfileLease::acquire(&traversal),
        Err(ProfileError::UnsafePath(_))
    ));
    assert!(!root.join("outside").exists());
    assert_eq!(fs::read_dir(&inside).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
}

#[test]
fn simultaneous_first_use_never_overwrites_a_published_seed() {
    let (_directory, root) = owned_root();
    let barrier = Arc::new(Barrier::new(8));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let root = root.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                match ProfileLease::acquire(root) {
                    Ok(lease) => Some(lease.seed(None, true).unwrap().unwrap()),
                    Err(ProfileError::Busy(_)) => None,
                    Err(error) => panic!("unexpected competing-open error: {error}"),
                }
            })
        })
        .collect();
    let seeds: Vec<_> = threads
        .into_iter()
        .filter_map(|thread| thread.join().unwrap())
        .collect();
    assert!(!seeds.is_empty());
    assert!(seeds.iter().all(|seed| seed == &seeds[0]));
    let lease = ProfileLease::acquire(root).unwrap();
    assert_eq!(lease.seed(None, true).unwrap(), Some(seeds[0]));
}

#[test]
fn profile_process_probe() {
    let Some(root) = std::env::var_os("NOXVIOLA_PROFILE_PROBE_ROOT") else {
        return;
    };
    match std::env::var("NOXVIOLA_PROFILE_PROBE_MODE").as_deref() {
        Ok("busy") => assert!(matches!(
            ProfileLease::acquire(root),
            Err(ProfileError::Busy(_))
        )),
        Ok("exit-locked") => {
            let lease = ProfileLease::acquire(root).unwrap();
            lease.seed(None, true).unwrap();
            // Deliberately bypass Drop: the operating system must release locks.
            std::process::exit(0);
        }
        _ => panic!("unknown probe mode"),
    }
}

#[test]
fn profile_lease_blocks_a_separate_process_and_recovers_after_process_exit() {
    let (_directory, root) = owned_root();
    let lease = ProfileLease::acquire(&root).unwrap();
    let original = lease.seed(None, true).unwrap();
    let probe = |mode: &str| {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "profile_process_probe", "--nocapture"])
            .env("NOXVIOLA_PROFILE_PROBE_ROOT", &root)
            .env("NOXVIOLA_PROFILE_PROBE_MODE", mode)
            .output()
            .unwrap()
    };
    let busy = probe("busy");
    assert!(
        busy.status.success(),
        "{}",
        String::from_utf8_lossy(&busy.stdout)
    );
    drop(lease);
    assert!(probe("exit-locked").status.success());
    let recovered = ProfileLease::acquire(&root).unwrap();
    assert_eq!(recovered.seed(None, true).unwrap(), original);
}

#[cfg(unix)]
#[test]
fn symlinked_profile_and_seed_cannot_touch_their_targets() {
    use std::os::unix::fs::symlink;
    let (_directory, root) = owned_root();
    let target = root.join("target");
    fs::create_dir(&target).unwrap();
    let link = root.join("link");
    symlink(&target, &link).unwrap();
    assert!(matches!(
        ProfileLease::acquire(&link),
        Err(ProfileError::UnsafePath(_))
    ));
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
    let sensitive = root.join("sensitive");
    fs::write(&sensitive, b"12345\n").unwrap();
    let lease = ProfileLease::under_root(&root, "profile").unwrap();
    symlink(&sensitive, lease.path().join(PROFILE_SEED_FILE)).unwrap();
    assert!(lease.seed(None, true).is_err());
    assert_eq!(fs::read(sensitive).unwrap(), b"12345\n");
}

#[cfg(unix)]
#[test]
fn hardlinked_seed_and_lock_are_rejected_without_mutation() {
    let (_directory, root) = owned_root();
    let outside = root.join("source");
    fs::write(&outside, b"12345\n").unwrap();
    let lease = ProfileLease::under_root(&root, "profile").unwrap();
    fs::hard_link(&outside, lease.path().join(PROFILE_SEED_FILE)).unwrap();
    assert!(matches!(
        lease.seed(None, true),
        Err(ProfileError::UnsafePath(_))
    ));
    let another = root.join("another");
    fs::create_dir(&another).unwrap();
    fs::hard_link(&outside, another.join(PROFILE_LOCK_FILE)).unwrap();
    assert!(matches!(
        ProfileLease::acquire(another),
        Err(ProfileError::UnsafePath(_))
    ));
    assert_eq!(fs::read(outside).unwrap(), b"12345\n");
}

#[cfg(unix)]
#[test]
fn new_profile_metadata_is_private_to_the_owner() {
    use std::os::unix::fs::PermissionsExt;
    let (_directory, root) = owned_root();
    let lease = ProfileLease::under_root(&root, "private").unwrap();
    lease.seed(None, true).unwrap();
    for path in [
        lease.path().to_owned(),
        lease.path().join(PROFILE_LOCK_FILE),
        lease.path().join(PROFILE_SEED_FILE),
    ] {
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
    }
}
