use std::fs;

use kotodama_app_core::settings::{AppSettings, Error, Preferences, Settings, Value};

#[test]
fn edits_only_the_given_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kotodama.toml");
    let text = "# hi\r\n[client] # client\r\n  fps  =  3.0  # slow\r\nlook = { glide=false }\r\n[other]\r\n'Ä' = '''x'''";
    fs::write(&path, text).unwrap();
    let mut settings = Settings::load(&path).unwrap();
    settings
        .save(&[
            ("client.fps", 8.0.into()),
            ("client.look.glide", true.into()),
        ])
        .unwrap();
    let expected = text.replace("3.0", "8.0").replace("false", "true");
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    settings
        .save(&[
            ("client.mic", true.into()),
            ("client.look.border", 0.5.into()),
        ])
        .unwrap();
    assert!(settings.client().mic);
    assert_eq!(settings.client().look.border, 0.5);
    assert!(fs::read_to_string(&path)
        .unwrap()
        .ends_with("mic = true\r\n[other]\r\n'Ä' = '''x'''"));
}

#[test]
fn conflict_including_a_file_that_appeared_since_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new/kotodama.toml");
    let mut a = Settings::load(&path).unwrap();
    let mut b = Settings::load(&path).unwrap();
    assert!(!path.exists());
    a.save(&[
        ("client.look.glide", false.into()),
        ("gateway.mock_step_ms", 4.into()),
    ])
    .unwrap();
    assert!(!Settings::load(&path).unwrap().client().look.glide);
    assert!(matches!(b.save(&[]), Err(Error::Conflict)));
    fs::write(&path, "# changed\n").unwrap();
    assert!(matches!(
        a.save(&[("client.live", false.into())]),
        Err(Error::Conflict)
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), "# changed\n");
}

#[test]
fn rejects_invalid_settings_without_echoing_source_or_changing_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kotodama.toml");
    let text = "[gateway]\nmodel = 'mock'\n";
    fs::write(&path, text).unwrap();
    let mut settings = Settings::load(&path).unwrap();
    for (key, value) in [
        ("client.jpeg_quality", 256.into()),
        ("gateway.mock_step_ms", (-1).into()),
        ("gateway.model", "https://host?key=private-key".into()),
        ("client.screen", "private-key".into()),
    ] {
        let error = settings
            .save(&[("client.fps", 17.0.into()), (key, value)])
            .unwrap_err();
        assert!(!format!("{error:?} {error}").contains("private-key"));
        assert_ne!(settings.client().fps, 17.0);
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
    let bad = "[gateway]\nmodel = 'private-key";
    fs::write(&path, bad).unwrap();
    let error = Settings::load(&path).err().unwrap();
    assert!(matches!(
        error,
        Error::Invalid {
            line: 2,
            column: 2..,
            ..
        }
    ));
    assert!(!format!("{error:?} {error}").contains("private-key"));
    assert_eq!(fs::read_to_string(&path).unwrap(), bad);
}

#[test]
fn warnings_and_relative_policy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kotodama.toml");
    fs::write(&path, "[gateway]\nunsafe_allow_all=true").unwrap();
    let mut settings = Settings::load(&path).unwrap();
    assert!(settings.gateway().unsafe_allow_all);
    for (model, remote) in [
        ("mock", false),
        ("ws://127.1.2.3:9000", false),
        ("wss://[::1]/model", false),
        ("ws://LOCALHOST:80", false),
        ("ws://localhost.example.com", true),
        ("wss://localhost@remote.example/", true),
    ] {
        settings.save(&[("gateway.model", model.into())]).unwrap();
        assert_eq!(settings.remote_model(), remote, "{model}");
    }
    fs::write(dir.path().join("policy.toml"), "max_text_len=10").unwrap();
    assert!(settings
        .save(&[("gateway.policy_file", "policy.toml".into())])
        .is_err());
    settings
        .save(&[
            ("gateway.unsafe_allow_all", false.into()),
            ("gateway.policy_file", "policy.toml".into()),
        ])
        .unwrap();
}

#[cfg(unix)]
#[test]
fn follows_links_and_preserves_permissions() {
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kotodama.toml");
    let target = dir.path().join("nested/file");
    symlink("nested/file", &path).unwrap();
    let mut settings = Settings::load(&path).unwrap();
    settings.save(&[]).unwrap();
    assert!(path.is_symlink() && target.is_file());
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    let old = target.metadata().unwrap();
    settings
        .save(&[("client.screen", "synthetic".into())])
        .unwrap();
    let new = target.metadata().unwrap();
    assert!(path.is_symlink());
    assert_ne!(old.ino(), new.ino());
    assert_eq!(new.mode() & 0o777, 0o640);
    assert!(fs::read_to_string(target).unwrap().contains("synthetic"));
}

#[test]
fn app_only_preferences_and_broken_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kotodama.toml");
    let app = dir.path().join("app.toml");
    let mut settings = AppSettings::load(&path).unwrap();
    let size = "[800, 600]".parse::<Value>().unwrap();
    settings
        .save(&[
            ("window_size", size),
            ("launch_at_login", true.into()),
            ("hotkey", "Ctrl+K".into()),
        ])
        .unwrap();
    assert!(!path.exists());
    let loaded = AppSettings::load(&path).unwrap();
    let p = loaded.preferences();
    assert_eq!(p.window_size, Some([800, 600]));
    assert!(p.launch_at_login);
    assert_eq!(p.hotkey, "Ctrl+K");
    for broken in [b"[broken".as_slice(), b"hotkey = false", b"hotkey = \xff"] {
        fs::write(&app, broken).unwrap();
        assert!(matches!(settings.save(&[]), Err(Error::Conflict)));
        let mut fallback = AppSettings::load(&path).unwrap();
        assert_eq!(fallback.preferences(), &Preferences::default());
        assert!(fallback.error().is_some());
        assert!(fallback.save(&[("launch_at_login", true.into())]).is_err());
        assert_eq!(fs::read(&app).unwrap(), broken);
    }
}
