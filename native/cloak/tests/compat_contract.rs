#![cfg(feature = "runtime")]

use noxviola_cloak::compat::{REFERENCE_COMMIT, SourceBundle, Target};
use std::{ffi::OsStr, fs, path::Path};

fn original() -> SourceBundle {
    SourceBundle::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("compat/upstream")).unwrap()
}

fn copy_snapshot(destination: &Path) {
    let source = original();
    for relative in source.manifest().files.keys() {
        let path = destination.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::copy(source.root().join(relative), path).unwrap();
    }
}

#[test]
fn every_preserved_source_file_matches_the_pinned_upstream_blob() {
    let result = original().verify().unwrap();
    assert_eq!(result.reference_commit, REFERENCE_COMMIT);
    assert_eq!(result.verified_files, 249);
    assert_eq!(result.verified_bytes, 8_180_896);
    assert!(!result.external_dependencies_verified);
    let manifest = original();
    for required in [
        "LICENSE",
        "BINARY-LICENSE.md",
        "cloakbrowser/human/patch.py",
        "js/src/puppeteer.ts",
        "dotnet/src/CloakBrowser.Generators/InterfaceDelegationGenerator.cs",
        "examples/integrations/selenium_example.py",
        "bin/cloakserve",
    ] {
        assert!(
            manifest.manifest().files.contains_key(required),
            "{required}"
        );
    }
}

#[test]
fn source_tampering_and_missing_files_stop_adapter_execution() {
    let temporary = tempfile::tempdir().unwrap();
    copy_snapshot(temporary.path());
    let bundle = SourceBundle::open(temporary.path()).unwrap();
    let path = temporary.path().join("cloakbrowser/__init__.py");
    let original = fs::read(&path).unwrap();
    let mut modified = original.clone();
    modified[0] ^= 1;
    fs::write(&path, modified).unwrap();
    assert!(
        bundle
            .command(Target::Python, OsStr::new("python3"), &[])
            .is_err()
    );
    fs::write(&path, original).unwrap();
    bundle.verify().unwrap();
    fs::remove_file(path).unwrap();
    assert!(bundle.verify().is_err());
}

#[test]
fn adapters_use_direct_arguments_and_keep_passthrough_values_intact() {
    let bundle = original();
    let sensitive = "value with spaces;$(never-a-shell)";
    let command = bundle
        .command(
            Target::Python,
            OsStr::new("custom-python"),
            &[sensitive.into()],
        )
        .unwrap();
    assert_eq!(command.as_std().get_program(), "custom-python");
    let args: Vec<_> = command.as_std().get_args().collect();
    assert_eq!(
        args,
        [
            OsStr::new("-m"),
            OsStr::new("cloakbrowser"),
            OsStr::new(sensitive)
        ]
    );
    assert_eq!(command.as_std().get_current_dir(), Some(bundle.root()));
    for target in [
        Target::Serve,
        Target::Test,
        Target::FetchWidevine,
        Target::Dotnet,
    ] {
        bundle
            .command(target, OsStr::new("interpreter"), &[])
            .unwrap();
    }
    let diagnostic = bundle
        .command(Target::Test, OsStr::new("python3"), &[])
        .unwrap();
    let arguments: Vec<_> = diagnostic.as_std().get_args().collect();
    assert_eq!(arguments[0], "-u");
    assert!(Path::new(arguments[1]).ends_with("examples/stealth_test.py"));
    assert_eq!(arguments[2], "--no-screenshots");
}

#[test]
fn public_cli_verifies_the_source_bundle() {
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_noxviola-cloak"))
        .args(["compat", "verify"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(value["verified_files"], 249);
    assert_eq!(value["reference_commit"], REFERENCE_COMMIT);
}

#[test]
fn retained_server_and_diagnostic_help_never_start_an_interpreter_or_claim() {
    for target in ["serve", "test"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_noxviola-cloak"))
            .args([
                "compat",
                "--interpreter",
                "missing-interpreter-must-not-run",
                target,
                "--help",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("Retained cloak"));
        assert!(output.stderr.is_empty());
    }
}

#[cfg(unix)]
#[test]
fn public_cli_supervises_the_interpreter_and_preserves_its_exit_status() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let interpreter = directory.path().join("interpreter");
    fs::write(&interpreter, "#!/bin/sh\ntest \"$1\" = -m || exit 99\ntest \"$2\" = cloakbrowser || exit 98\ntest \"$3\" = 'value with spaces;$(literal)' || exit 97\nexit 7\n").unwrap();
    fs::set_permissions(&interpreter, fs::Permissions::from_mode(0o700)).unwrap();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_noxviola-cloak"))
        .args(["compat", "--interpreter"])
        .arg(interpreter)
        .args(["python", "value with spaces;$(literal)"])
        .output()
        .unwrap();
    assert_eq!(
        result.status.code(),
        Some(7),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(unix)]
#[test]
fn source_symlinks_are_rejected_even_when_the_link_target_matches() {
    use std::os::unix::fs::symlink;
    let temporary = tempfile::tempdir().unwrap();
    copy_snapshot(temporary.path());
    let path = temporary.path().join("LICENSE");
    fs::remove_file(&path).unwrap();
    symlink(original().root().join("LICENSE"), &path).unwrap();
    assert!(
        SourceBundle::open(temporary.path())
            .unwrap()
            .verify()
            .is_err()
    );
}
