use noxviola_cloak::native_profile::{NativeProfileError, NativeProfileOptions};
use std::ffi::OsString;

fn parse(args: &[&str]) -> Result<NativeProfileOptions, NativeProfileError> {
    NativeProfileOptions::parse(args.iter().map(OsString::from))
}

#[test]
fn legacy_default_is_preserved_and_portable_root_is_explicit() {
    let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let legacy = dir.path().join("existing");
    let exe = dir.path().join("app").join("noxviola.exe");
    let profile = parse(&[]).unwrap().acquire(&legacy, &exe).unwrap();
    assert_eq!(profile.directory(), legacy.canonicalize().unwrap());
    drop(profile);
    let portable = parse(&["--portable"])
        .unwrap()
        .acquire(&legacy, &exe)
        .unwrap();
    assert_eq!(
        portable.directory(),
        dir.path().join("app/noxviola-data").canonicalize().unwrap()
    );
}

#[test]
fn named_profiles_select_separate_actual_engine_storage() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let exe = root.path().join("noxviola");
    let personal = parse(&["--profile", "personal"])
        .unwrap()
        .acquire(root.path(), &exe)
        .unwrap();
    let work = parse(&["--profile", "work"])
        .unwrap()
        .acquire(root.path(), &exe)
        .unwrap();
    assert_ne!(personal.engine_directory(), work.engine_directory());
    assert!(!personal.receipt().source_patch_parity_verified);
    assert!(
        parse(&["--profile", "personal"])
            .unwrap()
            .acquire(root.path(), &exe)
            .is_err()
    );
    let seed = personal.seed();
    drop(personal);
    assert_eq!(
        parse(&["--profile", "personal"])
            .unwrap()
            .acquire(root.path(), &exe)
            .unwrap()
            .seed(),
        seed
    );
}

#[test]
fn unsupported_engine_flags_and_ambiguous_paths_are_never_ignored() {
    for args in [
        &["--fingerprint=12345"][..],
        &["--user-data-dir"][..],
        &["--profile"][..],
        &["--portable", "--user-data-dir", "data"][..],
    ] {
        assert!(parse(args).is_err());
    }
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    assert!(
        parse(&["--profile", "../outside"])
            .unwrap()
            .acquire(root.path(), &root.path().join("exe"))
            .is_err()
    );
}
