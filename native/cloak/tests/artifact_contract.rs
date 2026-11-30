use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};
use noxviola_cloak::artifact::{
    ArchiveFormat, ArtifactError, ManifestEntry, ReleaseManifest, VerifiedManifest, sha256_file,
};
use sha2::{Digest, Sha256};
use std::{fs, io::Write};

fn fixture(
    bytes: &[u8],
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    ReleaseManifest,
    SigningKey,
) {
    // macOS commonly spells TMPDIR through /var, a symlink to /private/var.
    // Use its canonical spelling so the no-link policy is tested unchanged.
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let archive = root.path().join("engine.bin");
    fs::write(&archive, bytes).unwrap();
    let digest = hex::encode(Sha256::digest(bytes));
    let entries = [
        ("bin".to_owned(), ManifestEntry::Directory),
        (
            "bin/noxviola".to_owned(),
            ManifestEntry::File {
                sha256: digest.clone(),
                size: bytes.len() as u64,
                executable: true,
            },
        ),
    ]
    .into();
    let manifest = ReleaseManifest {
        schema_version: 1,
        version: "0.1.0".into(),
        platform: "linux-x64".into(),
        archive_url: "https://example.com/noxviola/engine.bin".into(),
        archive_sha256: digest.clone(),
        archive_bytes: bytes.len() as u64,
        archive_format: ArchiveFormat::File,
        executable: "bin/noxviola".into(),
        executable_sha256: digest,
        unpacked_bytes: bytes.len() as u64,
        file_count: 2,
        entries,
    };
    (root, archive, manifest, SigningKey::from_bytes(&[42; 32]))
}
fn signed(manifest: &ReleaseManifest, key: &SigningKey) -> (Vec<u8>, String) {
    let raw = serde_json::to_vec(manifest).unwrap();
    let signature = base64::engine::general_purpose::STANDARD.encode(key.sign(&raw).to_bytes());
    (raw, signature)
}
fn verified(manifest: &ReleaseManifest, key: &SigningKey) -> VerifiedManifest {
    let (raw, signature) = signed(manifest, key);
    VerifiedManifest::verify(
        &raw,
        &signature,
        &[key.verifying_key().to_bytes()],
        &manifest.version,
        &manifest.platform,
    )
    .unwrap()
}

#[test]
fn signature_binds_exact_bytes_requested_version_and_platform() {
    let (_, _, manifest, key) = fixture(b"native engine");
    let (mut raw, signature) = signed(&manifest, &key);
    assert!(matches!(
        VerifiedManifest::verify(
            &raw,
            &signature,
            &[key.verifying_key().to_bytes()],
            "0.2.0",
            "linux-x64"
        ),
        Err(ArtifactError::VersionMismatch)
    ));
    assert!(matches!(
        VerifiedManifest::verify(
            &raw,
            &signature,
            &[key.verifying_key().to_bytes()],
            "0.1.0",
            "windows-x64"
        ),
        Err(ArtifactError::VersionMismatch)
    ));
    raw.push(b' ');
    assert!(matches!(
        VerifiedManifest::verify(
            &raw,
            &signature,
            &[key.verifying_key().to_bytes()],
            "0.1.0",
            "linux-x64"
        ),
        Err(ArtifactError::Signature)
    ));
}

#[test]
fn wrong_missing_and_malformed_keys_or_signatures_fail_closed() {
    let (_, _, manifest, key) = fixture(b"engine");
    let (raw, signature) = signed(&manifest, &key);
    for keys in [vec![], vec![[1; 32]]] {
        assert!(matches!(
            VerifiedManifest::verify(&raw, &signature, &keys, "0.1.0", "linux-x64"),
            Err(ArtifactError::Signature)
        ));
    }
    for signature in ["", "!!", "AAAA"] {
        assert!(matches!(
            VerifiedManifest::verify(
                &raw,
                signature,
                &[key.verifying_key().to_bytes()],
                "0.1.0",
                "linux-x64"
            ),
            Err(ArtifactError::Signature)
        ));
    }
}

#[test]
fn valid_install_is_atomic_reusable_and_verified_on_reuse() {
    let (root, archive, manifest, key) = fixture(b"engine bytes");
    let cache = root.path().join("cache");
    let release = verified(&manifest, &key);
    let installed = release.install_from_archive(&archive, &cache).unwrap();
    assert_eq!(fs::read(&installed.executable).unwrap(), b"engine bytes");
    assert_eq!(
        installed.executable_sha256,
        sha256_file(&installed.executable).unwrap()
    );
    assert_eq!(
        release
            .install_from_archive(&archive, &cache)
            .unwrap()
            .executable,
        installed.executable
    );
    fs::write(&installed.executable, b"changed").unwrap();
    assert!(matches!(
        release.install_from_archive(&archive, &cache),
        Err(ArtifactError::ExistingInstallation)
    ));
    assert_eq!(fs::read(&installed.executable).unwrap(), b"changed");
}

#[test]
fn archive_and_executable_hashes_are_checked_independently() {
    let (root, archive, mut manifest, key) = fixture(b"engine");
    let cache = root.path().join("cache");
    fs::write(&archive, b"tampered").unwrap();
    assert!(matches!(
        verified(&manifest, &key).install_from_archive(&archive, &cache),
        Err(ArtifactError::HashMismatch)
    ));
    assert!(!cache.join("0.1.0-linux-x64").exists());
    fs::write(&archive, b"engine").unwrap();
    manifest.executable_sha256 = "0".repeat(64);
    if let ManifestEntry::File { sha256, .. } = manifest.entries.get_mut("bin/noxviola").unwrap() {
        *sha256 = "0".repeat(64);
    }
    assert!(matches!(
        verified(&manifest, &key).install_from_archive(&archive, &cache),
        Err(ArtifactError::HashMismatch)
    ));
    assert!(!cache.join("0.1.0-linux-x64").exists());
    assert!(fs::read_dir(cache).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".noxviola-install-")
    }));
}

#[test]
fn signed_but_unsafe_metadata_is_rejected() {
    let (_, _, manifest, key) = fixture(b"engine");
    for path in [
        "../outside",
        "/absolute",
        "C:\\windows",
        "dir\\..\\outside",
        "CON",
        "nul.txt",
        "bin/file.",
        "release.json",
    ] {
        let mut invalid = manifest.clone();
        invalid.executable = path.into();
        let (raw, signature) = signed(&invalid, &key);
        assert!(
            VerifiedManifest::verify(
                &raw,
                &signature,
                &[key.verifying_key().to_bytes()],
                "0.1.0",
                "linux-x64"
            )
            .is_err(),
            "{path}"
        );
    }
    for version in ["../x", "1.2", "1.2.3/../../x", "1.2.3-beta"] {
        let mut invalid = manifest.clone();
        invalid.version = version.into();
        let (raw, signature) = signed(&invalid, &key);
        assert!(
            VerifiedManifest::verify(
                &raw,
                &signature,
                &[key.verifying_key().to_bytes()],
                version,
                "linux-x64"
            )
            .is_err()
        );
    }
}

#[test]
fn decompression_budget_prevents_publishing_partial_artifacts() {
    let (root, archive, mut manifest, key) = fixture(b"engine bytes");
    manifest.unpacked_bytes = 3;
    let cache = root.path().join("cache");
    let (raw, signature) = signed(&manifest, &key);
    assert!(matches!(
        VerifiedManifest::verify(
            &raw,
            &signature,
            &[key.verifying_key().to_bytes()],
            &manifest.version,
            &manifest.platform
        ),
        Err(ArtifactError::Budget)
    ));
    assert!(archive.is_file());
    assert!(!cache.join("0.1.0-linux-x64").exists());
}

#[test]
fn tar_regular_file_install_works_and_links_are_rejected() {
    for link in [false, true] {
        let (root, archive, mut manifest, key) = fixture(b"native engine");
        let output = fs::File::create(&archive).unwrap();
        let gzip = flate2::write::GzEncoder::new(output, flate2::Compression::fast());
        let mut tar = tar::Builder::new(gzip);
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        if link {
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_link_name("/outside").unwrap();
            header.set_size(0);
            header.set_cksum();
            tar.append_data(&mut header, "bin/noxviola", std::io::empty())
                .unwrap();
        } else {
            header.set_size(13);
            header.set_cksum();
            tar.append_data(&mut header, "bin/noxviola", &b"native engine"[..])
                .unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        manifest.archive_format = ArchiveFormat::TarGz;
        manifest.archive_sha256 = sha256_file(&archive).unwrap();
        manifest.archive_bytes = fs::metadata(&archive).unwrap().len();
        let result =
            verified(&manifest, &key).install_from_archive(&archive, &root.path().join("cache"));
        if link {
            assert!(matches!(result, Err(ArtifactError::UnsafeArchive)));
        } else {
            assert_eq!(
                fs::read(result.unwrap().executable).unwrap(),
                b"native engine"
            );
        }
    }
}

#[test]
fn zip_install_works_and_traversal_is_rejected() {
    for path in ["bin/noxviola", "../outside"] {
        let (root, archive, mut manifest, key) = fixture(b"native engine");
        let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
        zip.start_file(path, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"native engine").unwrap();
        zip.finish().unwrap();
        manifest.archive_format = ArchiveFormat::Zip;
        manifest.archive_sha256 = sha256_file(&archive).unwrap();
        manifest.archive_bytes = fs::metadata(&archive).unwrap().len();
        let result =
            verified(&manifest, &key).install_from_archive(&archive, &root.path().join("cache"));
        if path.starts_with("..") {
            assert!(matches!(result, Err(ArtifactError::UnsafeArchive)));
            assert!(!root.path().join("outside").exists());
        } else {
            assert!(result.is_ok(), "{result:?}");
        }
    }
}

#[cfg(unix)]
#[test]
fn symlink_cache_never_modifies_its_target() {
    let (root, archive, manifest, key) = fixture(b"engine");
    let target = root.path().join("target");
    fs::create_dir(&target).unwrap();
    let cache = root.path().join("cache");
    std::os::unix::fs::symlink(&target, &cache).unwrap();
    assert!(matches!(
        verified(&manifest, &key).install_from_archive(&archive, &cache),
        Err(ArtifactError::UnsafeArchive)
    ));
    assert_eq!(fs::read_dir(target).unwrap().count(), 0);
}

fn complete_fixture() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    ReleaseManifest,
    SigningKey,
) {
    let (root, archive, mut manifest, key) = fixture(b"native engine");
    let files = [
        ("bin/noxviola", b"native engine".as_slice(), true),
        ("bin/helper", b"helper".as_slice(), true),
        ("lib/engine.so", b"library".as_slice(), false),
        ("lib/zero", b"".as_slice(), false),
    ];
    manifest.entries.clear();
    for directory in ["bin", "lib", "empty", "empty/nested"] {
        manifest
            .entries
            .insert(directory.into(), ManifestEntry::Directory);
    }
    manifest.unpacked_bytes = 0;
    let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
    for (path, bytes, executable) in files {
        zip.start_file(path, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(bytes).unwrap();
        manifest.entries.insert(
            path.into(),
            ManifestEntry::File {
                sha256: hex::encode(Sha256::digest(bytes)),
                size: bytes.len() as u64,
                executable,
            },
        );
        manifest.unpacked_bytes += bytes.len() as u64;
    }
    // ZIP deliberately omits directory records. The signed tree still preserves
    // both required parents and explicitly declared empty directories.
    zip.finish().unwrap();
    manifest.file_count = manifest.entries.len() as u64;
    manifest.archive_format = ArchiveFormat::Zip;
    manifest.archive_bytes = fs::metadata(&archive).unwrap().len();
    manifest.archive_sha256 = sha256_file(&archive).unwrap();
    (root, archive, manifest, key)
}

#[test]
fn complete_tree_preserves_helpers_resources_zero_files_and_empty_directories() {
    let (root, archive, manifest, key) = complete_fixture();
    let release = verified(&manifest, &key);
    let installed = release
        .install_from_archive(&archive, &root.path().join("cache"))
        .unwrap();
    assert_eq!(installed.verified_entries, 8);
    assert_eq!(
        fs::read(installed.directory.join("bin/helper")).unwrap(),
        b"helper"
    );
    assert_eq!(
        fs::read(installed.directory.join("lib/engine.so")).unwrap(),
        b"library"
    );
    assert_eq!(
        fs::metadata(installed.directory.join("lib/zero"))
            .unwrap()
            .len(),
        0
    );
    assert!(installed.directory.join("empty/nested").is_dir());
    assert_eq!(
        release
            .verify_installation(&installed.directory)
            .unwrap()
            .verified_entries,
        8
    );
    assert!(
        fs::read_dir(root.path().join("cache"))
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".noxviola-install-"))
    );
}

#[test]
fn cached_support_file_mutations_fail_and_are_preserved_on_reinstall() {
    for path in ["bin/helper", "lib/engine.so"] {
        let (root, archive, manifest, key) = complete_fixture();
        let release = verified(&manifest, &key);
        let cache = root.path().join("cache");
        let installed = release.install_from_archive(&archive, &cache).unwrap();
        let changed = installed.directory.join(path);
        let replacement = vec![b'X'; fs::metadata(&changed).unwrap().len() as usize];
        fs::write(&changed, &replacement).unwrap();
        assert!(matches!(
            release.verify_installation(&installed.directory),
            Err(ArtifactError::HashMismatch)
        ));
        assert!(matches!(
            release.install_from_archive(&archive, &cache),
            Err(ArtifactError::ExistingInstallation)
        ));
        assert_eq!(fs::read(changed).unwrap(), replacement);
    }
}

#[test]
fn cache_reuse_rejects_missing_unknown_or_type_changed_entries() {
    for mutation in [
        "missing",
        "extra_file",
        "extra_directory",
        "missing_empty_directory",
        "directory_replaced_by_file",
    ] {
        let (root, archive, manifest, key) = complete_fixture();
        let release = verified(&manifest, &key);
        let installed = release
            .install_from_archive(&archive, &root.path().join("cache"))
            .unwrap();
        match mutation {
            "missing" => fs::remove_file(installed.directory.join("lib/engine.so")).unwrap(),
            "extra_file" => fs::write(installed.directory.join("injected.dll"), b"extra").unwrap(),
            "extra_directory" => fs::create_dir(installed.directory.join("undeclared")).unwrap(),
            "missing_empty_directory" => {
                fs::remove_dir(installed.directory.join("empty/nested")).unwrap()
            }
            "directory_replaced_by_file" => {
                fs::remove_dir(installed.directory.join("empty/nested")).unwrap();
                fs::write(installed.directory.join("empty/nested"), b"fake directory").unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            release.verify_installation(&installed.directory).is_err(),
            "{mutation}"
        );
    }
}

#[test]
fn both_installation_receipts_must_match_the_verified_manifest() {
    for receipt in ["release.json", "release.sig"] {
        let (root, archive, manifest, key) = complete_fixture();
        let release = verified(&manifest, &key);
        let installed = release
            .install_from_archive(&archive, &root.path().join("cache"))
            .unwrap();
        fs::write(installed.directory.join(receipt), b"tampered receipt").unwrap();
        assert!(matches!(
            release.verify_installation(&installed.directory),
            Err(ArtifactError::ExistingInstallation)
        ));
    }
}

#[test]
fn complete_signed_entry_list_rejects_missing_parents_and_excess_budgets() {
    let (_, _, manifest, key) = complete_fixture();
    for mutation in ["parent", "bytes", "count", "reserved", "case_collision"] {
        let mut changed = manifest.clone();
        match mutation {
            "parent" => {
                changed.entries.remove("lib");
            }
            "bytes" => changed.unpacked_bytes = 1,
            "count" => changed.file_count = 1,
            "reserved" => {
                changed
                    .entries
                    .insert("release.sig".into(), ManifestEntry::Directory);
                changed.file_count += 1;
            }
            "case_collision" => {
                changed
                    .entries
                    .insert("BIN".into(), ManifestEntry::Directory);
                changed.file_count += 1;
            }
            _ => unreachable!(),
        }
        let (raw, signature) = signed(&changed, &key);
        assert!(
            VerifiedManifest::verify(
                &raw,
                &signature,
                &[key.verifying_key().to_bytes()],
                &changed.version,
                &changed.platform
            )
            .is_err(),
            "{mutation}"
        );
    }
}

#[test]
fn signed_archive_byte_length_is_enforced_before_extraction() {
    let (root, archive, mut manifest, key) = complete_fixture();
    manifest.archive_bytes += 1;
    let cache = root.path().join("cache");
    assert!(matches!(
        verified(&manifest, &key).install_from_archive(&archive, &cache),
        Err(ArtifactError::HashMismatch)
    ));
    assert!(!cache.join("0.1.0-linux-x64").exists());
    assert!(fs::read_dir(cache).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".noxviola-install-")
    }));
}

#[test]
fn archive_support_contents_must_match_manifest_even_when_main_binary_matches() {
    let (root, archive, mut manifest, key) = complete_fixture();
    if let ManifestEntry::File { sha256, .. } = manifest.entries.get_mut("lib/engine.so").unwrap() {
        *sha256 = "f".repeat(64);
    }
    let cache = root.path().join("cache");
    assert!(matches!(
        verified(&manifest, &key).install_from_archive(&archive, &cache),
        Err(ArtifactError::HashMismatch)
    ));
    assert!(!cache.join("0.1.0-linux-x64").exists());
}

#[test]
fn an_existing_empty_release_directory_is_not_replaced() {
    let (root, archive, manifest, key) = complete_fixture();
    let cache = root.path().join("cache");
    let preexisting = cache.join("0.1.0-linux-x64");
    fs::create_dir_all(&preexisting).unwrap();
    assert!(matches!(
        verified(&manifest, &key).install_from_archive(&archive, &cache),
        Err(ArtifactError::ExistingInstallation)
    ));
    assert_eq!(fs::read_dir(preexisting).unwrap().count(), 0);
}

fn tar_member(path: &str, bytes: &[u8]) -> Vec<u8> {
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gzip);
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o755);
    header.set_size(bytes.len() as u64);
    header.set_cksum();
    tar.append_data(&mut header, path, bytes).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

#[test]
fn an_entry_hidden_after_tar_eof_in_a_second_gzip_member_is_rejected() {
    let (root, archive, mut manifest, key) = fixture(b"native engine");
    let mut bytes = tar_member("bin/noxviola", b"native engine");
    bytes.extend_from_slice(&tar_member("hidden-library.so", b"unlisted"));
    fs::write(&archive, &bytes).unwrap();
    manifest.archive_format = ArchiveFormat::TarGz;
    manifest.archive_bytes = bytes.len() as u64;
    manifest.archive_sha256 = sha256_file(&archive).unwrap();
    assert!(matches!(
        verified(&manifest, &key).install_from_archive(&archive, &root.path().join("cache")),
        Err(ArtifactError::UnsafeArchive)
    ));
}

#[test]
fn truncated_gzip_footer_cannot_publish_an_otherwise_valid_executable() {
    let (root, archive, mut manifest, key) = fixture(b"native engine");
    let mut bytes = tar_member("bin/noxviola", b"native engine");
    bytes.truncate(bytes.len() - 4);
    fs::write(&archive, &bytes).unwrap();
    manifest.archive_format = ArchiveFormat::TarGz;
    manifest.archive_bytes = bytes.len() as u64;
    manifest.archive_sha256 = sha256_file(&archive).unwrap();
    assert!(
        verified(&manifest, &key)
            .install_from_archive(&archive, &root.path().join("cache"))
            .is_err()
    );
    assert!(!root.path().join("cache/0.1.0-linux-x64").exists());
}

#[cfg(unix)]
#[test]
fn executable_modes_are_verified_for_main_and_helper_files() {
    use std::os::unix::fs::PermissionsExt;
    let (root, archive, manifest, key) = complete_fixture();
    let release = verified(&manifest, &key);
    let installed = release
        .install_from_archive(&archive, &root.path().join("cache"))
        .unwrap();
    assert_eq!(
        fs::metadata(installed.directory.join("bin/helper"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0o111
    );
    assert_eq!(
        fs::metadata(installed.directory.join("lib/engine.so"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
    fs::set_permissions(
        installed.directory.join("bin/helper"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert!(matches!(
        release.verify_installation(&installed.directory),
        Err(ArtifactError::ExistingInstallation)
    ));
}

#[cfg(unix)]
#[test]
fn installation_links_and_backslash_aliases_do_not_satisfy_signed_entries() {
    for mutation in ["symlink", "hardlink", "backslash"] {
        let (root, archive, manifest, key) = complete_fixture();
        let release = verified(&manifest, &key);
        let installed = release
            .install_from_archive(&archive, &root.path().join("cache"))
            .unwrap();
        let helper = installed.directory.join("bin/helper");
        fs::remove_file(&helper).unwrap();
        let outside = root.path().join("outside-helper");
        fs::write(&outside, b"helper").unwrap();
        match mutation {
            "symlink" => std::os::unix::fs::symlink(&outside, &helper).unwrap(),
            "hardlink" => fs::hard_link(&outside, &helper).unwrap(),
            "backslash" => fs::write(installed.directory.join("bin\\helper"), b"helper").unwrap(),
            _ => unreachable!(),
        }
        assert!(
            release.verify_installation(&installed.directory).is_err(),
            "{mutation}"
        );
        assert_eq!(fs::read(outside).unwrap(), b"helper");
    }
}
