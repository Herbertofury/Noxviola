#![cfg(feature = "runtime")]

use serde_json::{Value, json};
use std::process::Command;

fn command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_noxviola-cloak"))
}

#[test]
fn public_plan_redacts_proxy_credentials_and_does_not_launch() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let path = root.path().join("launch.json");
    let config = json!({
        "proxy": {
            "server": "socks5://127.0.0.1:1080",
            "username": "fixture-user-secret",
            "password": "fixture-password-secret"
        },
        "fingerprint_seed": 12345
    });
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let output = command()
        .arg("plan")
        .arg("--config")
        .arg(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("fixture-user-secret"));
    assert!(!text.contains("fixture-password-secret"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("secret"));
    let plan: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(plan["launched"], false);
    assert_eq!(plan["source_patch_parity_verified"], false);
    assert_eq!(plan["proxy"]["authenticated"], true);
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[test]
fn profile_cli_preserves_identity_across_independent_processes() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let invoke = || {
        let output = command()
            .arg("profile")
            .arg("--root")
            .arg(root.path())
            .args(["--name", "work"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let first = invoke();
    let second = invoke();
    assert!(first["seed"].is_u64());
    assert_eq!(first["seed"], second["seed"]);
    assert_eq!(first["profile"], second["profile"]);
}

#[test]
fn parity_cli_cannot_report_unverified_engine_work_as_complete() {
    let output = command()
        .args(["parity", "--require-complete"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["full_literal_parity"], false);
    assert_eq!(report["pure_rust_browser_engine_verified"], false);
}

#[test]
fn serve_cli_exposes_the_local_geoip_database_option() {
    let output = command().args(["serve", "--help"]).output().unwrap();
    assert!(output.status.success());
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("--geoip-database")
    );
}

#[test]
fn public_fingerprint_cli_surface_reaches_the_prepared_engine_arguments() {
    let flags = [
        "--fingerprint=43021",
        "--headless=false",
        "--stealth-args=true",
        "--fingerprint-platform=macos",
        "--fingerprint-gpu-vendor=Intel",
        "--fingerprint-hardware-concurrency=8",
        "--fingerprint-device-memory=8",
        "--fingerprint-screen-width=1920",
        "--fingerprint-screen-height=1080",
        "--fingerprint-platform-version=14.0.0",
        "--fingerprint-storage-quota=4096",
        "--fingerprint-taskbar-height=95",
        "--fingerprint-webrtc-ip=203.0.113.8",
        "--fingerprint-noise=false",
        "--fingerprint-allow-3p-cookies",
        "--fingerprint-sapi-voices=false",
        "--fingerprint-max-touch-points=5",
        "--fingerprint-search-engine=duckduckgo",
        "--fingerprint-transparent-proxy",
        "--fingerprint-transparent-proxy-dns=local",
        "--fingerprint-portable-cookies",
        "--fingerprint-timezone=Europe/Athens",
        "--fingerprint-locale=en-US,el-GR",
        "--enable-blink-features=FakeShadowRoot",
        "--license-route=direct",
        "--arg=--disable-gpu",
        "--",
        "--no-pings",
    ];
    let output = command().arg("plan").args(flags).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(plan["headless"], false);
    assert_eq!(plan["launched"], false);
    let arguments = plan["arguments"].as_array().unwrap();
    for expected in flags.into_iter().filter(|flag| {
        flag.starts_with("--fingerprint")
            || flag.starts_with("--enable-blink")
            || flag.starts_with("--license-route")
    }) {
        assert!(
            arguments.contains(&json!(expected)),
            "missing public flag {expected}"
        );
    }
    for expected in ["--lang=en-US,el-GR", "--disable-gpu", "--no-pings"] {
        assert!(arguments.contains(&json!(expected)));
    }
}

#[test]
fn cli_context_and_environment_overrides_preserve_configuration_and_redact_secrets() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let config = root.path().join("launch.json");
    let environment = root.path().join("environment.json");
    std::fs::write(
        &config,
        serde_json::to_vec(&json!({
            "headless":false,"engine_options":{"license_key":"cb_fixture_cli_secret"},
            "context":{"extra_http_headers":{"X-Preserved":"header-secret"}}
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        &environment,
        b"{\"ONLY_ENV\":\"environment-secret\",\"OMIT\":null}",
    )
    .unwrap();
    let output = command()
        .arg("plan")
        .arg("--config")
        .arg(config)
        .arg("--env-file")
        .arg(environment)
        .args([
            "--viewport=900x700",
            "--screen=1600x1200",
            "--header=X-Added:another-header-secret",
            "--bypass-csp",
            "--service-workers=block",
            "--http-username-env=NOXVIOLA_TEST_HTTP_USER",
            "--http-password-env=NOXVIOLA_TEST_HTTP_PASS",
            "--http-origin=https://example.test",
        ])
        .env("NOXVIOLA_TEST_HTTP_USER", "http-user-secret")
        .env("NOXVIOLA_TEST_HTTP_PASS", "http-password-secret")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    for secret in [
        "cb_fixture_cli_secret",
        "header-secret",
        "another-header-secret",
        "environment-secret",
        "http-user-secret",
        "http-password-secret",
    ] {
        assert!(!text.contains(secret));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(secret));
    }
    let plan: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(plan["headless"], false);
    assert_eq!(
        plan["context"]["viewport"],
        json!({"width":900,"height":700})
    );
    assert_eq!(
        plan["context"]["screen"],
        json!({"width":1600,"height":1200})
    );
    assert_eq!(plan["context"]["header_count"], 2);
    assert_eq!(plan["context"]["bypass_csp"], true);
    assert_eq!(plan["context"]["service_workers"], "block");
    assert_eq!(plan["context"]["http_credentials_supplied"], true);
    assert_eq!(plan["engine_options"]["environment_replaced"], true);
    assert!(
        !plan["arguments"]
            .as_array()
            .unwrap()
            .contains(&json!("--start-maximized"))
    );
}

#[test]
fn doctor_reports_custom_cache_license_without_launch_or_key_disclosure() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let cache = root.path().join("cache");
    std::fs::create_dir(&cache).unwrap();
    let key = cache.join("license.key");
    std::fs::write(&key, "cb_fixture_custom_cache_key\n").unwrap();
    let executable = root.path().join("not-executable");
    std::fs::write(&executable, "fixture only").unwrap();
    let output = command()
        .args(["doctor", "--quick", "--json"])
        .arg("--cache-dir")
        .arg(&cache)
        .env("CLOAKBROWSER_BINARY_PATH", &executable)
        .env_remove("CLOAKBROWSER_LICENSE_KEY")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("cb_fixture_custom_cache_key"));
    let info: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        info["engine_compatibility"]["license_source"],
        "custom_cache_file"
    );
    assert_eq!(info["engine_compatibility"]["license_present"], true);
    assert_eq!(
        info["engine_compatibility"]["license_validation_performed"],
        false
    );
    assert_eq!(info["launch"]["tested"], false);
    assert_eq!(
        info["public_fingerprint_flags"].as_array().unwrap().len(),
        21
    );
    assert!(info["external_engine"]["sha256"].is_string());
    assert_eq!(
        std::fs::read_to_string(key).unwrap(),
        "cb_fixture_custom_cache_key\n"
    );
    assert_eq!(std::fs::read_to_string(executable).unwrap(), "fixture only");
}
