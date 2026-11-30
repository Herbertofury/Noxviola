// Compile and execute the exact desktop session path without a graphics driver.
// These tests qualify bootstrap/storage only, not Servo rendering or cookies.
#[allow(dead_code)]
#[path = "../../hermes/apps/hermes-desktop/src/session.rs"]
mod desktop_session;
use noxviola_cloak::native_profile::NativeProfileOptions;

#[test]
fn native_desktop_saves_reopens_and_excludes_a_second_writer() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let executable = root.path().join("noxviola");
    let options = NativeProfileOptions {
        profile: Some("work".into()),
        ..Default::default()
    };
    let profile = options.acquire(root.path(), &executable).unwrap();
    let seed = profile.seed();
    let (mut session, store) = desktop_session::SessionStore::open(profile).unwrap();
    assert!(options.acquire(root.path(), &executable).is_err());
    session.tabs.push(noxviola_core::Tab {
        id: "work-tab".into(),
        url: "https://work.example/".into(),
        title: "Work fixture".into(),
        identity: "personal".into(),
        extra: Default::default(),
    });
    session.active_id = Some("work-tab".into());
    store.finish(Some(session)).unwrap();
    let profile = options.acquire(root.path(), &executable).unwrap();
    assert_eq!(profile.seed(), seed);
    let (restored, store) = desktop_session::SessionStore::open(profile).unwrap();
    assert_eq!(restored.tabs[0].url, "https://work.example/");
    store.finish(None).unwrap();
}

#[test]
fn two_native_profiles_keep_session_files_and_engine_paths_separate() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let executable = root.path().join("noxviola");
    for name in ["personal", "work"] {
        let profile = NativeProfileOptions {
            profile: Some(name.into()),
            ..Default::default()
        }
        .acquire(root.path(), &executable)
        .unwrap();
        let (mut session, store) = desktop_session::SessionStore::open(profile).unwrap();
        session.tabs.push(noxviola_core::Tab {
            id: format!("{name}-tab"),
            url: format!("https://{name}.example/"),
            title: name.into(),
            identity: "personal".into(),
            extra: Default::default(),
        });
        session.active_id = Some(format!("{name}-tab"));
        store.finish(Some(session)).unwrap();
    }
    for name in ["personal", "work"] {
        let profile = NativeProfileOptions {
            profile: Some(name.into()),
            ..Default::default()
        }
        .acquire(root.path(), &executable)
        .unwrap();
        assert!(
            profile
                .engine_directory()
                .ends_with(format!("profiles/{name}/engine"))
        );
        let (session, store) = desktop_session::SessionStore::open(profile).unwrap();
        assert_eq!(session.tabs[0].url, format!("https://{name}.example/"));
        store.finish(None).unwrap();
    }
}

#[test]
fn error_path_drop_finishes_queued_save_before_unlocking() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let executable = root.path().join("noxviola");
    let options = NativeProfileOptions::default();
    let profile = options.acquire(root.path(), &executable).unwrap();
    let (mut session, store) = desktop_session::SessionStore::open(profile).unwrap();
    session.tabs.push(noxviola_core::Tab {
        id: "queued".into(),
        url: "https://saved.example/".into(),
        title: "Saved".into(),
        identity: "personal".into(),
        extra: Default::default(),
    });
    session.active_id = Some("queued".into());
    store
        .sender()
        .send(desktop_session::Message::Save {
            session,
            revision: 1,
        })
        .unwrap();
    drop(store);
    let profile = options.acquire(root.path(), &executable).unwrap();
    let (saved, store) = desktop_session::SessionStore::open(profile).unwrap();
    assert_eq!(saved.tabs[0].url, "https://saved.example/");
    store.finish(None).unwrap();
}

#[test]
fn rendering_owner_keeps_profile_exclusive_after_session_worker_finishes() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let options = NativeProfileOptions::default();
    let rendering_owner = std::rc::Rc::new(
        options
            .acquire(root.path(), &root.path().join("exe"))
            .unwrap(),
    );
    let (session, store) =
        desktop_session::SessionStore::open(std::rc::Rc::clone(&rendering_owner)).unwrap();
    store.finish(Some(session)).unwrap();
    assert!(
        options
            .acquire(root.path(), &root.path().join("exe"))
            .is_err()
    );
    drop(rendering_owner);
    assert!(
        options
            .acquire(root.path(), &root.path().join("exe"))
            .is_ok()
    );
}

#[cfg(unix)]
#[test]
fn linked_engine_storage_is_rejected_without_modifying_target() {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let outside = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let profile = NativeProfileOptions::default()
        .acquire(root.path(), &root.path().join("exe"))
        .unwrap();
    std::os::unix::fs::symlink(outside.path(), profile.engine_directory()).unwrap();
    assert!(profile.prepare_engine_directory().is_err());
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
}
