use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use baro_core::profiles::Trigger;
use barod::client::{default_hosts_registry_path, load_host_registry, load_lenses};
use barod::preferences::{HostEdit, LensEdit, preview_lens, save_host, save_lens};

struct Sandbox(PathBuf);

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
// REASON(2026-12-19): The public save APIs use process-wide config paths. Isolate them in a child.
#[expect(clippy::disallowed_types)]
fn preference_edits_preserve_saved_data() -> io::Result<()> {
    if let Some(root) = std::env::var_os("BARO_PREFERENCES_TEST_ROOT") {
        let root = PathBuf::from(root);
        assert_eq!(default_hosts_registry_path(), root.join("hosts.json"));
        assert_eq!(
            std::env::var_os("BARO_LENSES_PATH"),
            Some(root.join("lenses.json").into())
        );
        check_lenses(&root.join("lenses.json"))?;
        return check_hosts(&root.join("hosts.json"));
    }

    let dir = std::env::temp_dir().join(format!("baro-preferences-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let root = Sandbox(dir);
    let result = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "preference_edits_preserve_saved_data"])
        .env("BARO_PREFERENCES_TEST_ROOT", &root.0)
        .env("BARO_HOSTS_PATH", root.0.join("hosts.json"))
        .env("BARO_LENSES_PATH", root.0.join("lenses.json"))
        .output()?;
    assert!(result.status.success(), "{result:?}");
    assert!(root.0.join("hosts.json").is_file());
    assert!(root.0.join("lenses.json").is_file());
    Ok(())
}

fn check_lenses(path: &Path) -> io::Result<()> {
    let initial = load_lenses()?;
    let create = LensEdit::Create {
        from: "Gaming".into(),
        name: "Play".into(),
    };
    let preview = preview_lens(&initial, &create).map_err(io::Error::other)?;
    assert!(!path.exists());
    let mut profile = preview
        .config()
        .profiles
        .last()
        .ok_or_else(|| io::Error::other("missing new profile"))?
        .clone();
    assert_eq!(profile.name, "Play");
    assert_eq!(profile.when, Trigger::Never);
    assert_eq!(save_lens(&initial, create)?, preview);
    let preferred = save_lens(
        &preview,
        LensEdit::Prefer {
            host: "lab".into(),
            name: "Play".into(),
        },
    )?;
    profile.name = "Arcade".into();
    profile.filter = "game".into();
    let rename = LensEdit::Replace {
        original: "play".into(),
        profile: profile.clone(),
    };
    let bytes = fs::read(path)?;
    assert_eq!(
        save_lens(&preview, rename.clone()).err().map(|e| e.kind()),
        Some(ErrorKind::WouldBlock)
    );
    assert_eq!(fs::read(path)?, bytes);
    let renamed = save_lens(&preferred, rename)?;
    assert_eq!(renamed.label(renamed.preferred("lab")), "Arcade");
    assert_eq!(renamed.config().profiles.last(), Some(&profile));
    assert_eq!(load_lenses()?, renamed);

    let bytes = fs::read(path)?;
    profile.memory_warning = 82;
    for invalid in [
        LensEdit::Replace {
            original: "Arcade".into(),
            profile,
        },
        LensEdit::Move {
            name: "Gaming".into(),
            position: 0,
        },
        LensEdit::Delete("Default".into()),
        LensEdit::Restore("Gaming".into()),
        LensEdit::Prefer {
            host: " ".into(),
            name: "Default".into(),
        },
    ] {
        assert!(preview_lens(&renamed, &invalid).is_err());
        assert!(save_lens(&renamed, invalid).is_err());
        assert_eq!(fs::read(path)?, bytes);
    }
    fs::write(path, "{broken")?;
    assert_eq!(
        save_lens(&renamed, LensEdit::Delete("Arcade".into()))
            .err()
            .map(|e| e.kind()),
        Some(ErrorKind::InvalidData)
    );
    assert_eq!(fs::read(path)?, b"{broken");
    Ok(())
}

fn check_hosts(path: &Path) -> io::Result<()> {
    let initial = load_host_registry(path)?;
    let host = |original: Option<&str>, label: &str, endpoints: &[&str]| HostEdit::Save {
        original: original.map(str::to_owned),
        label: label.into(),
        endpoints: endpoints.iter().map(|s| (*s).to_owned()).collect(),
        icon: Some("server".into()),
    };
    let tcp = "tcp://127.0.0.1:1234";
    let ssh = "ssh://lab";
    let first = save_host(&initial, host(None, "lab", &[tcp, ssh]))?;
    let both = save_host(&first, host(None, "other", &[tcp]))?;
    let bytes = fs::read(path)?;
    assert_eq!(
        save_host(&first, HostEdit::Remove("lab".into()))
            .err()
            .map(|e| e.kind()),
        Some(ErrorKind::WouldBlock)
    );
    assert_eq!(fs::read(path)?, bytes);
    for invalid in [
        host(None, "lab", &[tcp]),
        host(Some("lab"), "other", &[ssh]),
        host(Some("missing"), "new", &[tcp]),
        host(Some("lab"), "lab", &[]),
        host(Some("lab"), "lab", &[tcp, "tcp://bad:0"]),
        host(None, " ", &[tcp]),
        HostEdit::Remove("missing".into()),
    ] {
        assert!(save_host(&both, invalid).is_err());
        assert_eq!(fs::read(path)?, bytes);
    }
    let updated = save_host(&both, host(Some("lab"), "studio", &[ssh, tcp]))?;
    assert_eq!(load_host_registry(path)?, updated);
    assert_eq!(updated.get("other"), both.get("other"));
    assert!(updated.get("lab").is_none());
    let studio = updated
        .list()
        .first()
        .ok_or_else(|| io::Error::other("missing first host"))?;
    assert_eq!(studio.label.as_str(), "studio");
    assert_eq!(studio.icon.as_deref(), Some("server"));
    assert_eq!(
        studio
            .endpoints
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        [ssh, tcp]
    );
    let remaining = save_host(&updated, HostEdit::Remove("studio".into()))?;
    assert_eq!(remaining.list().len(), 1);
    assert_eq!(remaining.get("other"), both.get("other"));
    assert_eq!(load_host_registry(path)?, remaining);

    fs::write(path, "{broken")?;
    assert_eq!(
        save_host(&remaining, HostEdit::Remove("other".into()))
            .err()
            .map(|e| e.kind()),
        Some(ErrorKind::InvalidData)
    );
    assert_eq!(fs::read(path)?, b"{broken");
    Ok(())
}
