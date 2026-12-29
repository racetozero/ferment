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
        let f = Self::new(input(), catalog());
        symlink(f.plan.app_path(), f.root.join("1.9/Example.app")).unwrap();
        f
    }

    fn pkg() -> Self {
        Self::new(installer(), pkg_catalog())
    }

    fn new(request: Value, cask: CaskRecord) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let platform = Platform::detect();
        let paths = Paths::resolve(&platform, |k| match k {
            "FERMENT_PREFIX" => Some(base.join("prefix")),
            "HOMEBREW_CACHE" => Some(base.join("cache")),
            _ => None,
        });
        let plan = Plan::read("example", request.to_string().as_bytes()).unwrap();
        let root = paths.caskroom.join("example");
        let actions = plan.actions(&cask).unwrap();
        let fixture = Self {
            _temp: dir,
            config: Config { platform, paths },
            plan,
            root,
            actions,
        };
        fixture.seed();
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
        if self.plan.pkg.is_none() {
            tab["source"]["bundle_short_version"] = json!(&self.plan.from);
            tab["source"]["bundle_version"] = json!("20");
        }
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

fn installer() -> Value {
    let mut plan = input();
    plan["from"] = json!("1.2.3.9");
    plan["version"] = json!("1.2.3.10");
    plan["build"] = json!("10");
    plan["pkg"] = json!({
        "file":"Example.pkg","id":"org.example.pkg","release_key":"ReleaseVersion",
        "channel_key":"ReleaseChannel","channel":"preview"
    });
    plan
}

fn pkg_catalog() -> CaskRecord {
    CaskRecord {
        version: Some("1.2.3.10".into()),
        raw_artifacts: vec![
            json!([":uninstall",{":pkgutil":"org.example.pkg",":quit":"org.example.App"}]),
            json!([":pkg", ["Example.pkg"]]),
            json!([":zap",{":trash":["~/demo"]}]),
        ],
        ..catalog()
    }
}

#[test]
fn installer_requires_a_literal_identity_and_exact_version_mapping() {
    for (key, value) in [
        ("file", "../Example.pkg"),
        ("id", "--help"),
        ("id", "org.example.*"),
        ("channel_key", "Build.nested"),
        ("channel_key", "ReleaseVersion"),
        ("release_key", "CFBundleVersion"),
        ("release_key", "X] = 1"),
        ("channel", "preview\""),
        ("unknown", "x"),
    ] {
        let mut data = installer();
        data["pkg"][key] = json!(value);
        assert!(
            Plan::read("example", data.to_string().as_bytes()).is_err(),
            "{key}"
        );
    }
    for (key, value) in [
        ("from", json!("1.2.3")),
        ("version", json!("1.2.4.5.10")),
        ("build", json!("11")),
        ("pkg", Value::Null),
        ("pkg", json!({})),
        (
            "pkg",
            json!([
                "Example.pkg",
                "org.example.pkg",
                "ReleaseVersion",
                "ReleaseChannel",
                "preview"
            ]),
        ),
    ] {
        let mut data = installer();
        data[key] = value;
        assert!(
            Plan::read("example", data.to_string().as_bytes()).is_err(),
            "{key}"
        );
    }
}

#[test]
fn installer_rejects_unpinned_or_executable_actions() {
    let plan = Plan::read("example", installer().to_string().as_bytes()).unwrap();
    let mut no_pin = installer();
    no_pin.as_object_mut().unwrap().remove("pkg");
    let plain = Plan::read("example", no_pin.to_string().as_bytes()).unwrap();
    assert!(plain.actions(&pkg_catalog()).is_err());
    let mut cask = pkg_catalog();
    cask.raw_artifacts.push(json!([":pkg", ["Example.pkg"]]));
    assert!(plan.actions(&cask).is_err());
    assert_eq!(
        plan.actions(&pkg_catalog()).unwrap(),
        json!([
            {"uninstall":[{"pkgutil":"org.example.pkg","quit":"org.example.App"}]},
            {"zap":[{"trash":["~/demo"]}]}
        ])
    );
    for (index, stanza) in [
        (0, json!([":uninstall",{":pkgutil":"org.other.pkg"}])),
        (0, json!([":uninstall",{":pkgutil":["org.example.pkg"]}])),
        (
            0,
            json!([":uninstall",{":pkgutil":"org.example.pkg",":script":"remove"}]),
        ),
        (1, json!([":pkg", ["Example.pkg", "extra.pkg"]])),
        (1, json!([":pkg", ["Other.pkg"]])),
        (1, json!([":pkg", ["Example.pkg"], {}])),
        (1, json!([":app", ["Example.app"]])),
        (2, json!([":zap", {":pkgutil":"org.example.pkg"}])),
        (2, json!([":postflight", ":empty_block"])),
    ] {
        let mut cask = pkg_catalog();
        cask.raw_artifacts[index] = stanza;
        assert!(plan.actions(&cask).is_err());
    }
}

#[test]
fn installer_refresh_never_relabels_or_copies_a_payload() {
    let mut f = Fixture::pkg();
    let parent = identity(&f.root).unwrap();
    let old = f.root.join(&f.plan.from);
    let payload = old.join("Example.pkg");
    fs::write(&payload, b"original").unwrap();
    let staged = identity(&payload).unwrap();
    let mut expected = f.read();
    let mut checks = 0;
    f.run(|| {
        checks += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(checks, 2);
    expected["source"]["version"] = json!("1.2.3.10");
    assert_eq!(
        fs::read(f.receipt()).unwrap(),
        serde_json::to_vec_pretty(&expected).unwrap()
    );
    let current = f.root.join(&f.plan.version);
    assert_eq!(fs::read_dir(&current).unwrap().count(), 0);
    let saved = identity(&f.receipt()).unwrap();
    assert!(matches!(f.run(|| Ok(())).unwrap(), Outcome::Current(_)));
    assert!(f.run(|| bail!("installer changed")).is_err());
    assert_eq!(identity(&f.receipt()).unwrap(), saved);

    // A subsequent release can reuse a pre-existing empty stage.
    f.plan.from = f.plan.version;
    f.plan.version = "1.2.3.11".into();
    f.plan.build = "11".into();
    let next = f.root.join(&f.plan.version);
    fs::create_dir(&next).unwrap();
    let empty = identity(&next).unwrap();
    f.run(|| Ok(())).unwrap();
    assert_eq!(identity(&next).unwrap(), empty);
    assert_eq!(identity(&payload).unwrap(), staged);
    assert_eq!(fs::read(payload).unwrap(), b"original");
    assert_eq!(identity(&f.root).unwrap(), parent);
    assert_eq!(f.read()["source"]["version"], "1.2.3.11");
    assert!(f.backup().is_none());
}

#[test]
fn installer_rejects_ambiguous_stages_and_inconsistent_tabs() {
    for event in [
        "missing",
        "redirect",
        "occupied",
        "future",
        "unexpected",
        "bundle",
        "uninstall",
        "linked metadata",
    ] {
        let f = Fixture::pkg();
        let new = f.root.join(&f.plan.version);
        let mut tab = f.read();
        match event {
            "missing" => fs::remove_dir(f.root.join(&f.plan.from)).unwrap(),
            "redirect" => symlink(f.root.join(&f.plan.from), &new).unwrap(),
            "occupied" => {
                fs::create_dir(&new).unwrap();
                fs::write(new.join("keep"), "payload").unwrap();
            }
            "future" => fs::create_dir(f.root.join("1.2.3.11")).unwrap(),
            "unexpected" => fs::create_dir(f.root.join("1.2.3.9.upgrading")).unwrap(),
            "bundle" => {
                tab["source"]["bundle_version"] = json!("9");
                tab["source"]["bundle_short_version"] = json!(&f.plan.from);
                f.save(&tab);
            }
            "uninstall" => {
                tab["uninstall_artifacts"][0]["uninstall"][0]["pkgutil"] = json!("org.other.pkg");
                f.save(&tab);
            }
            "linked metadata" => {
                let other = f.config.paths.prefix.join("other");
                fs::rename(f.root.join(".metadata"), &other).unwrap();
                symlink(other, f.root.join(".metadata")).unwrap();
            }
            _ => unreachable!(),
        }
        let before = fs::read(f.receipt()).unwrap();
        assert!(
            f.run(|| panic!("unexpected verification for {event}"))
                .is_err(),
            "{event}"
        );
        assert_eq!(fs::read(f.receipt()).unwrap(), before);
        if event == "occupied" {
            assert_eq!(fs::read(new.join("keep")).unwrap(), b"payload");
        }
        assert!(f.backup().is_none());
    }
}

#[test]
fn current_installer_can_still_have_the_original_payload() {
    let f = Fixture::pkg();
    f.run(|| Ok(())).unwrap();
    let current = f.root.join(&f.plan.version);
    let payload = current.join("Example.pkg");
    fs::write(&payload, "existing").unwrap();
    let before = (identity(&f.receipt()).unwrap(), identity(&payload).unwrap());
    let mut checks = 0;
    let result = f
        .run(|| {
            checks += 1;
            Ok(())
        })
        .unwrap();
    assert!(matches!(result, Outcome::Current(_)));
    assert_eq!(checks, 1);
    assert_eq!(
        (identity(&f.receipt()).unwrap(), identity(&payload).unwrap()),
        before
    );
    assert_eq!(fs::read(&payload).unwrap(), b"existing");
    assert!(f.backup().is_none());
}

#[test]
fn installer_rollback_removes_only_our_own_empty_stage() {
    for event in [
        "receipt", "existing", "occupied", "replaced", "lock", "before", "sibling",
    ] {
        let f = Fixture::pkg();
        let new = f.root.join(&f.plan.version);
        if event == "existing" {
            fs::create_dir(&new).unwrap();
        }
        let before = fs::read(f.receipt()).unwrap();
        let mut calls = 0;
        let outcome = f.run(|| {
            calls += 1;
            if calls == 1 && event == "before" {
                fs::create_dir(&new)?;
            }
            if calls == 2 {
                assert!(new.is_dir());
                match event {
                    "receipt" | "existing" => bail!("installer changed"),
                    "occupied" => fs::write(new.join("keep"), "payload")?,
                    "sibling" => fs::write(f.root.join("keep"), "unrelated")?,
                    "replaced" => {
                        fs::remove_dir(&new)?;
                        fs::create_dir(&new)?;
                    }
                    "lock" => fs::remove_file(f.config.paths.locks().join("example.cask.lock"))?,
                    _ => unreachable!(),
                }
            }
            Ok(())
        });
        assert!(outcome.is_err(), "{event}");
        assert_eq!(calls, if event == "before" { 1 } else { 2 });
        assert_eq!(
            new.is_dir(),
            !matches!(event, "receipt" | "sibling"),
            "{event}"
        );
        if event == "sibling" {
            assert_eq!(fs::read(f.root.join("keep")).unwrap(), b"unrelated");
        }
        if event == "occupied" {
            assert_eq!(fs::read(new.join("keep")).unwrap(), b"payload");
        }
        if event == "lock" {
            assert_eq!(
                fs::read(f.backup().unwrap().join("INSTALL_RECEIPT.json")).unwrap(),
                before
            );
        } else {
            assert_eq!(fs::read(f.receipt()).unwrap(), before);
            assert!(f.backup().is_none());
        }
    }
}
