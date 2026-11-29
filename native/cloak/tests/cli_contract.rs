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
