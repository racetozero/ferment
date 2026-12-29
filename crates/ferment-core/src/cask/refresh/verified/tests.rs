use super::*;
use crate::config::{Paths, Platform};
use std::os::unix::fs::symlink;

fn input() -> Value {
    json!({"token":"example","app":"Example.app","from":"1.9","version":"1.10",
        "build":"21","bundle_id":"org.example.App","team_id":"ABC123DE45"})
}

fn catalog() -> CaskRecord {
    CaskRecord {
        tap_string: Some("homebrew/cask".into()),
        version: Some("1.10".into()),
        auto_updates: Some(true),
        sha256: Some("a".repeat(64)),
        raw_artifacts: vec![
            json!([":app", ["Example.app"]]),
            json!([":zap",{":trash":["~/demo"]}]),
        ],
        ..Default::default()
    }
}

#[test]
fn check_expectations_before_any_writes() {
    for (key, value) in [
        ("from", "1.10"),
        ("from", "1.11"),
        ("version", "latest"),
        ("app", "../Example.app"),
        ("token", "another"),
        ("bundle_id", r#"x" or true"#),
        ("team_id", "short"),
        ("build", "*"),
        ("unknown", "ignored"),
    ] {
        let mut request = input();
        request[key] = json!(value);
        assert!(
            Plan::read("example", request.to_string().as_bytes()).is_err(),
            "{key}"
        );
    }
    let duplicate = input()
        .to_string()
        .replacen('{', r#"{"app":"Other.app","#, 1);
    assert!(Plan::read("example", duplicate.as_bytes()).is_err());
    assert!(
        Plan::read(
            "example",
            format!("{}{}", input(), " ".repeat(4096)).as_bytes()
        )
        .is_err()
    );
    assert!(advances("1.9", "1.10") && !advances("1.9", "1.09"));
}

#[test]
fn plans_and_receipts_require_named_fields() {
    // Serde can also deserialize a struct from a positional array.
    let array = json!([
        "example",
        "1.9",
        "1.10",
        "Example.app",
        "org.example.App",
        "ABC123DE45",
        "21"
    ]);
    assert!(Plan::read("example", array.to_string().as_bytes()).is_err());
    for nested in [true, false] {
        let f = Fixture::app();
        let mut data = f.read();
        if nested {
            data["source"] = json!(["homebrew/cask", "1.9", null, null]);
        } else {
            data = json!([data["source"], true, false, data["uninstall_artifacts"]]);
        }
        f.save(&data);
        assert!(f.run(|| Ok(())).is_err());
        assert_eq!(f.read(), data);
    }
}

#[test]
fn signed_actions_must_be_unambiguous() {
    let plan = Plan::read("example", input().to_string().as_bytes()).unwrap();
    for change in [
        json!([":app", ["Other.app"]]),
        json!([":app", ["Example.app"], {}]),
        json!([":pkg", ["Example.pkg"]]),
        json!([":preflight", ":empty_block"]),
    ] {
        let mut cask = catalog();
        cask.raw_artifacts[0] = change;
        assert!(plan.actions(&cask).is_err());
    }
    let mut cask = catalog();
    cask.raw_artifacts[1] = json!([":zap",{":script":"cleanup"}]);
    assert!(plan.actions(&cask).is_err());
    let mut cask = catalog();
    cask.version = Some("1.9".into());
    assert!(plan.actions(&cask).is_err());
}

struct Fixture {
    _temp: tempfile::TempDir,
    config: Config,
    plan: Plan,
    root: PathBuf,
    actions: Value,
}

impl Fixture {
    fn app() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let platform = Platform::detect();
        let paths = Paths::resolve(&platform, |k| match k {
            "FERMENT_PREFIX" => Some(base.join("prefix")),
            "HOMEBREW_CACHE" => Some(base.join("cache")),
            _ => None,
        });
        let plan = Plan::read("example", input().to_string().as_bytes()).unwrap();
        let root = paths.caskroom.join("example");
        let actions = plan.actions(&catalog()).unwrap();
        let fixture = Self {
            _temp: dir,
            config: Config { platform, paths },
            plan,
            root,
            actions,
        };
        fixture.seed();
        symlink(
            fixture.plan.app_path(),
            fixture.root.join("1.9/Example.app"),
        )
        .unwrap();
        fixture
    }

    fn seed(&self) {
        let meta = self.root.join(".metadata");
        let casks = meta.join(&self.plan.from).join("20250101235959.123/Casks");
        fs::create_dir_all(&casks).unwrap();
        fs::create_dir_all(self.root.join(&self.plan.from)).unwrap();
        fs::write(casks.join("example.json"), b"{ }\n").unwrap();
        fs::write(meta.join("config.json"), b"{ }\n").unwrap();
        let mut tab = json!({"loaded_from_internal_api":true,"source":{"tap":"homebrew/cask","version":self.plan.from},
            "uninstall_flight_blocks":false,"uninstall_artifacts":self.actions,
            "installed_on_request":false,"extra":{"version":self.plan.from}});
        tab["source"]["bundle_short_version"] = json!(&self.plan.from);
        tab["source"]["bundle_version"] = json!("20");
        self.save(&tab);
    }

    fn receipt(&self) -> PathBuf {
        self.root.join(".metadata/INSTALL_RECEIPT.json")
    }
    fn save(&self, tab: &Value) {
        fs::write(self.receipt(), serde_json::to_vec_pretty(tab).unwrap()).unwrap();
    }
    fn read(&self) -> Value {
        state::read_json(&self.receipt()).unwrap()
    }
    fn run(&self, verify: impl FnMut() -> Result<()>) -> Result<Outcome> {
        transact(&self.config, &self.plan, &self.actions, verify)
    }
    fn backup(&self) -> Option<PathBuf> {
        fs::read_dir(&self.config.paths.caskroom)
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().starts_with(".refresh-"))
            .map(|e| e.path().join("ready"))
    }
}

#[test]
fn verified_retry_rechecks_evidence_without_a_second_exchange() {
    let f = Fixture::app();
    let mut want = f.read();
    let mut checks = 0;
    drop(
        f.run(|| {
            checks += 1;
            Ok(())
        })
        .unwrap(),
    );
    assert_eq!(checks, 2);
    want["source"]["version"] = json!("1.10");
    want["source"]["bundle_short_version"] = json!("1.10");
    want["source"]["bundle_version"] = json!("21");
    assert_eq!(
        fs::read(f.receipt()).unwrap(),
        serde_json::to_vec_pretty(&want).unwrap()
    );
    assert_eq!(
        fs::read_link(f.root.join("1.10/Example.app")).unwrap(),
        f.plan.app_path()
    );
    let id = identity(&f.root).unwrap();
    assert!(matches!(f.run(|| Ok(())).unwrap(), Outcome::Current(_)));
    assert!(f.run(|| bail!("publisher changed")).is_err());
    assert_eq!(identity(&f.root).unwrap(), id);
    assert!(f.backup().is_none());
}

#[test]
fn verified_rollback_never_discards_independent_changes() {
    for event in ["app", "pin", "live", "backup", "lock"] {
        let f = Fixture::app();
        let before = fs::read(f.receipt()).unwrap();
        let mut calls = 0;
        let error = f
            .run(|| {
                calls += 1;
                if calls == 2 {
                    assert_eq!(f.read()["source"]["version"], "1.10");
                    match event {
                        "app" => bail!("app changed"),
                        "pin" => {
                            let pin = state::pin_path(&f.config.paths, "example");
                            fs::create_dir_all(pin.parent().unwrap())?;
                            fs::write(pin, "")?;
                        }
                        "live" => fs::write(f.receipt(), b"another writer")?,
                        "backup" => {
                            fs::write(f.backup().unwrap().join(".metadata/config.json"), b"{}\n")?
                        }
                        "lock" => {
                            fs::remove_file(f.config.paths.locks().join("example.cask.lock"))?
                        }
                        _ => unreachable!(),
                    }
                }
                Ok(())
            })
            .err()
            .unwrap();
        assert_eq!(calls, 2);
        if matches!(event, "app" | "pin") {
            assert_eq!(fs::read(f.receipt()).unwrap(), before);
            assert!(f.backup().is_none() && f.root.join("1.9").is_dir());
        } else {
            assert!(error.to_string().contains("Recovery copy retained"));
            let backup = f.backup().unwrap();
            assert_eq!(
                backup.parent().unwrap().metadata().unwrap().mode() & 0o077,
                0
            );
            assert_eq!(
                fs::read(backup.join(".metadata/INSTALL_RECEIPT.json")).unwrap(),
                before
            );
            if event == "live" {
                assert_eq!(fs::read(f.receipt()).unwrap(), b"another writer");
            }
            if event == "backup" {
                assert_eq!(
                    fs::read(backup.join(".metadata/config.json")).unwrap(),
                    b"{}\n"
                );
            }
        }
    }
}

#[test]
fn ambiguous_receipts_never_reach_the_writer() {
    for change in [
        "marker",
        "more",
        "redirected",
        "hardlink",
        "tap",
        "action",
        "build",
        "null",
        "config",
        "missing",
    ] {
        let f = Fixture::app();
        let mut tab = f.read();
        let meta = f.root.join(".metadata");
        match change {
            "marker" => fs::write(
                meta.join("1.9/20250101235959.123/Casks/example.json"),
                br#"{"extra":true}"#,
            )
            .unwrap(),
            "more" => fs::write(f.root.join("1.9/extra"), "payload").unwrap(),
            "redirected" => {
                let link = f.root.join("1.9/Example.app");
                fs::remove_file(&link).unwrap();
                symlink("/Applications/Other.app", link).unwrap();
            }
            "hardlink" => fs::hard_link(f.receipt(), f.config.paths.prefix.join("other")).unwrap(),
            "tap" => tab["source"]["tap"] = json!("third/tap"),
            "action" => tab["uninstall_artifacts"][1] = json!({"zap":[{"trash":["other"]}]}),
            "build" => tab["source"]["bundle_version"] = json!("22"),
            "null" => tab["source"]["bundle_version"] = Value::Null,
            "config" => fs::write(
                meta.join("config.json"),
                br#"{"env":{"appdir":"/elsewhere"}}"#,
            )
            .unwrap(),
            "missing" => {
                tab["source"]
                    .as_object_mut()
                    .unwrap()
                    .remove("bundle_version");
            }
            _ => unreachable!(),
        }
        f.save(&tab);
        let prior = fs::read(f.receipt()).unwrap();
        assert!(
            f.run(|| panic!("unexpected check for {change}")).is_err(),
            "{change}"
        );
        assert_eq!(fs::read(f.receipt()).unwrap(), prior);
        assert!(f.backup().is_none());
    }
}

#[test]
fn lock_and_pin_directories_must_not_redirect() {
    for directory in ["locks", "pinned_casks"] {
        let f = Fixture::app();
        let outside = f.config.paths.prefix.join("outside");
        let state = f.config.paths.prefix.join("var/homebrew");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir(&outside).unwrap();
        symlink(&outside, state.join(directory)).unwrap();
        assert!(f.run(|| Ok(())).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        assert_eq!(f.read()["source"]["version"], "1.9");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn checked_exchange_preserves_extended_attributes() {
    let f = Fixture::app();
    let file = f.root.join(".metadata/config.json");
    xattr::set(&file, "org.example.note", b"keep").unwrap();
    xattr::set(f.root.join("1.9"), "org.example.note", b"stage").unwrap();
    f.run(|| Ok(())).unwrap();
    assert_eq!(
        xattr::get(file, "org.example.note").unwrap().unwrap(),
        b"keep"
    );
    assert_eq!(
        xattr::get(f.root.join("1.10"), "org.example.note")
            .unwrap()
            .unwrap(),
        b"stage"
    );
}

#[test]
fn do_not_delete_unrecognized_files_beside_the_backup() {
    let f = Fixture::app();
    let mut path = None;
    let out = f.run(|| {
        if let Some(ready) = f.backup() {
            let note = ready.parent().unwrap().join("keep");
            fs::write(&note, "another writer")?;
            path = Some(note);
        }
        Ok(())
    });
    assert!(out.is_err());
    assert_eq!(fs::read(path.unwrap()).unwrap(), b"another writer");
}
