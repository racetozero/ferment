//! End-to-end tests of read-only commands and fetch against a temporary prefix,
//! Caskroom and package index, so outdated, pinned and missing states can be
//! checked without touching the real Homebrew installation.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const TAG: &str = "arm64_sequoia";

const PAYLOAD: &str = r#"{"metadata":{"homebrew_version":"7.0.0","bottle_tag":"arm64_sequoia","generated_at":1},
"formulae":{
"foo":{"desc":"Foo tool","homepage":"https://foo.example","license":"MIT","stable_version":"1.2","revision":1,
  "stable_url_args":["https://foo.example/foo-1.2.tar.gz"],"stable_checksum":"aa","stable_dependencies":["libbar",{"buildtool":":build"}],
  "bottle_checksum":"0123","ruby_source_checksum":"ff"},
"libbar":{"desc":"Bar library","homepage":"https://bar.example","license":"MIT","stable_version":"2.0",
  "stable_url_args":["https://bar.example/bar-2.0.tar.gz"],"bottle_checksum":"4567","ruby_source_checksum":"ee"},
"buildtool":{"desc":"Builds things","homepage":"https://build.example","stable_version":"3.0",
  "stable_url_args":["https://build.example/b-3.0.tar.gz"],"ruby_source_checksum":"dd"},
"lonely":{"desc":"Needs nothing","homepage":"https://lonely.example","stable_version":"0.1",
  "stable_url_args":["https://lonely.example/l-0.1.tar.gz"],"ruby_source_checksum":"cc"}},
"casks":{"app":{"names":["App"],"desc":"An app","homepage":"https://app.example","version":"2.0",
  "url_args":["https://app.example/App-2.0.dmg"],"sha256":"bb","raw_artifacts":[[":app",["App.app"]]],
  "ruby_source_path":"Casks/a/app.rb","ruby_source_checksum":{":sha256":"aa"}},
"selfupd":{"names":["Selfupd"],"version":"3.0","auto_updates":true,"url_args":["https://s.example/S-3.0.zip"],
  "sha256":"bb","raw_artifacts":[[":app",["Selfupd.app"]]]},
"helper":{"names":["Helper"],"version":"3.0","auto_updates":true,"url_args":["https://h.example/H-3.0.zip"],
  "sha256":"bb","raw_artifacts":[[":app",["Helper.app"]],[":pkg",["Helper.pkg"]]]},
"pkgonly":{"names":["Pkgonly"],"version":"3.0","auto_updates":true,"url_args":["https://p.example/P-3.0.pkg"],
  "sha256":"bb","raw_artifacts":[[":pkg",["P.pkg"]]]},
"behind":{"names":["Behind"],"version":"3.0","auto_updates":true,"url_args":["https://b.example/B-3.0.zip"],
  "sha256":"bb","raw_artifacts":[[":app",["Behind.app"]]]}},
"formula_aliases":{"foo-alias":"foo"},"formula_renames":{},"cask_renames":{},"formula_tap_migrations":{},"cask_tap_migrations":{}}"#;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        Self::with_payload(PAYLOAD)
    }

    fn with_payload(payload: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let internal = root.join("cache/api/internal");
        std::fs::create_dir_all(&internal).unwrap();
        // The index is trusted when its recorded source fingerprint matches
        // the signed file's size and modification time.
        let jws = internal.join(format!("packages.{TAG}.jws.json"));
        std::fs::write(&jws, b"{}").unwrap();
        let meta = std::fs::metadata(&jws).unwrap();
        let fingerprint = (
            meta.len(),
            meta.mtime() as u64 * 1_000_000_000 + meta.mtime_nsec() as u64,
        );
        let platform = ferment_core::config::Platform::detect();
        let index = internal.join(format!("packages.{TAG}.fmidx"));
        ferment_core::index::write(&index, payload, &platform, fingerprint).unwrap();
        for dir in [
            "prefix/Cellar",
            "prefix/Caskroom",
            "prefix/opt",
            "prefix/var/homebrew/linked",
            "prefix/var/homebrew/pinned",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        Fixture { _dir: dir, root }
    }

    fn prefix(&self) -> PathBuf {
        self.root.join("prefix")
    }

    /// Install a keg with a receipt; `linked` adds the opt and linked links.
    fn keg(&self, name: &str, version: &str, linked: bool, on_request: bool, deps: &[&str]) {
        let keg = self.prefix().join("Cellar").join(name).join(version);
        std::fs::create_dir_all(keg.join("bin")).unwrap();
        std::fs::write(keg.join("bin").join(name), b"#!/bin/sh\n").unwrap();
        let runtime: Vec<serde_json::Value> =
            deps.iter().map(|dep| serde_json::json!({"full_name": dep, "version": "2.0", "declared_directly": true})).collect();
        let receipt = serde_json::json!({
            "installed_on_request": on_request,
            "poured_from_bottle": true,
            "built_as_bottle": true,
            "time": 1,
            "runtime_dependencies": runtime,
            "source": {"tap": "homebrew/core", "versions": {"stable": version, "version_scheme": 0}},
        });
        std::fs::write(keg.join("INSTALL_RECEIPT.json"), receipt.to_string()).unwrap();
        if linked {
            for link in [
                self.prefix().join("opt").join(name),
                self.prefix().join("var/homebrew/linked").join(name),
            ] {
                let _ = std::fs::remove_file(&link);
                let depth = if link.parent().unwrap().ends_with("opt") {
                    "../"
                } else {
                    "../../../"
                };
                std::os::unix::fs::symlink(format!("{depth}Cellar/{name}/{version}"), &link)
                    .unwrap();
            }
        }
    }

    fn pin(&self, name: &str, version: &str) {
        std::os::unix::fs::symlink(
            format!("../../../Cellar/{name}/{version}"),
            self.prefix().join("var/homebrew/pinned").join(name),
        )
        .unwrap();
    }

    fn cask(&self, token: &str, version: &str) {
        let caskroom = self.prefix().join("Caskroom").join(token);
        let casks = caskroom
            .join(".metadata")
            .join(version)
            .join("20260101000000.000")
            .join("Casks");
        std::fs::create_dir_all(&casks).unwrap();
        std::fs::write(casks.join(format!("{token}.json")), b"{}").unwrap();
        std::fs::create_dir_all(caskroom.join(version)).unwrap();
    }

    /// Install an `auto_updates` cask whose receipt lists `artifacts` and
    /// whose app `app` (in the cask's appdir) reports `short`.
    fn app_cask(
        &self,
        token: &str,
        version: &str,
        artifacts: serde_json::Value,
        app: &str,
        short: &str,
    ) {
        self.cask(token, version);
        let metadata = self.prefix().join("Caskroom").join(token).join(".metadata");
        let receipt = serde_json::json!({
            "uninstall_artifacts": artifacts,
            "source": {"tap": "homebrew/cask", "version": version},
        });
        std::fs::write(metadata.join("INSTALL_RECEIPT.json"), receipt.to_string()).unwrap();
        let appdir = self.root.join("Applications");
        let config = serde_json::json!({"explicit": {"appdir": appdir}});
        std::fs::write(metadata.join("config.json"), config.to_string()).unwrap();
        let contents = appdir.join(app).join("Contents");
        std::fs::create_dir_all(&contents).unwrap();
        std::fs::write(
            contents.join("Info.plist"),
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
                 <key>CFBundleShortVersionString</key><string>{short}</string>\
                 </dict></plist>\n"
            ),
        )
        .unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn run_env(&self, args: &[&str], name: &str, value: &str) -> Output {
        self.command().args(args).env(name, value).output().unwrap()
    }

    fn command(&self) -> Command {
        self.program(env!("CARGO_BIN_EXE_fm"))
    }

    fn program(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("PATH", "/usr/bin:/bin")
            .env("FERMENT_PREFIX", self.prefix())
            .env("HOMEBREW_CACHE", self.root.join("cache"))
            .env("FERMENT_BOTTLE_TAG", TAG)
            .env("HOMEBREW_NO_COLOR", "1")
            .env("HOMEBREW_NO_AUTO_UPDATE", "1");
        command
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

const PKG_URL: &str = "https://app.example/Example.pkg";
const PKG: &[u8] = b"example package";

fn cached_pkg(payload: &str) -> Fixture {
    let fixture = Fixture::with_payload(payload);
    let downloads = fixture.root.join("cache/downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let key = ferment_core::sha256_hex(PKG_URL.as_bytes());
    std::fs::write(downloads.join(format!("{key}--Example.pkg")), PKG).unwrap();
    fixture
}

fn cached_app() -> Fixture {
    let mut payload: serde_json::Value = serde_json::from_str(PAYLOAD).unwrap();
    payload["casks"]["app"] = serde_json::json!({
        "version": "2.0", "url_args": [PKG_URL], "sha256": ferment_core::sha256_hex(PKG),
        "raw_artifacts": [[":pkg", ["Example.pkg"]]]
    });
    cached_pkg(&payload.to_string())
}

fn tap_pkg(fixture: &Fixture, tap: &str, token: &str, version: &str) {
    let casks = fixture
        .prefix()
        .join("Library/Taps")
        .join(tap)
        .join("Casks");
    std::fs::create_dir_all(&casks).unwrap();
    let checksum = ferment_core::sha256_hex(PKG);
    std::fs::write(
        casks.join(format!("{token}.rb")),
        format!(
            r#"cask "{token}" do
  version "{version}"
  url "{PKG_URL}"
  sha256 "{checksum}"
  pkg "Example.pkg"
end
"#
        ),
    )
    .unwrap();
}

/// `fm fetch --cask <names>` with this test's environment.
fn fetch_casks(fixture: &Fixture, names: &[&str]) -> Output {
    fixture
        .command()
        .env("HOMEBREW_NO_SUDO", "1")
        .env("HOMEBREW_CASK_OPTS", "--no-quarantine")
        .args(["fetch", "--cask"])
        .args(names)
        .output()
        .unwrap()
}

#[test]
fn fetch_cask_verifies_cached_pkg_once_without_installing() {
    let fixture = cached_app();
    let checksum = ferment_core::sha256_hex(PKG);
    let output = fetch_casks(
        &fixture,
        &["app", "homebrew/cask/app", "Homebrew/homebrew-cask/App"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    // Piped output carries no download messages, as in brew.
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output).matches(&checksum).count(), 1);
    // brew prints `Downloaded to:` only for a new download.
    assert!(!stderr(&output).contains("Downloaded to:"));
    let link = fixture.root.join("cache/Cask/app--2.0.pkg");
    assert_eq!(std::fs::read(link).unwrap(), PKG);
    assert!(!fixture.prefix().join("Caskroom/app").exists());

    let agent = fixture.run(&["fetch", "--agent", "--cask", "app"]);
    let envelope: serde_json::Value = serde_json::from_slice(&agent.stdout).unwrap();
    assert_eq!(envelope["ok"], true);
    assert!(envelope["data"]["lines"].to_string().contains(&checksum));
}

#[test]
fn fetch_cask_resolves_every_name_before_downloading() {
    let fixture = cached_app();
    let mixed = fetch_casks(&fixture, &["app", "missing"]);
    assert_eq!(mixed.status.code(), Some(1));
    assert!(
        stderr(&mixed).contains("Error: Cask 'missing' is unavailable"),
        "{}",
        stderr(&mixed)
    );
    assert!(stdout(&mixed).is_empty(), "{}", stdout(&mixed));
    assert!(!fixture.root.join("cache/Cask/app--2.0.pkg").exists());
}

#[test]
fn install_reports_an_unavailable_cask_as_brew_does() {
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .env("HOMEBREW_NO_SUDO", "1")
        .args(["install", "--cask", "missing"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output)
            .starts_with("Error: Cask 'missing' is unavailable: No Cask with this name exists."),
        "{}",
        stderr(&output)
    );
}

/// Serve `body` over HTTP on a local port. Returns the URL and a count of
/// the requests served.
fn serve(body: &'static [u8]) -> (String, Arc<AtomicUsize>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/Example.pkg", listener.local_addr().unwrap());
    let served = Arc::new(AtomicUsize::new(0));
    let count = served.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                request.push(byte[0]);
            }
            count.fetch_add(1, Ordering::SeqCst);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    (url, served)
}

#[test]
fn fetch_cask_force_downloads_again() {
    let (url, served) = serve(PKG);
    let mut payload: serde_json::Value = serde_json::from_str(PAYLOAD).unwrap();
    payload["casks"]["app"] = serde_json::json!({
        "version": "2.0", "url_args": [url], "sha256": ferment_core::sha256_hex(PKG),
        "raw_artifacts": [[":pkg", ["Example.pkg"]]]
    });
    let fixture = Fixture::with_payload(&payload.to_string());

    let first = fetch_casks(&fixture, &["app"]);
    assert!(first.status.success(), "{}", stderr(&first));
    assert!(
        stderr(&first).contains("Downloaded to:"),
        "{}",
        stderr(&first)
    );
    assert_eq!(served.load(Ordering::SeqCst), 1);

    let cached = fetch_casks(&fixture, &["app"]);
    assert!(cached.status.success(), "{}", stderr(&cached));
    assert!(!stdout(&cached).contains("Downloaded to:"));
    assert_eq!(served.load(Ordering::SeqCst), 1);

    // A second cached name for the same URL must not satisfy --force.
    let downloads = fixture.root.join("cache/downloads");
    let cached = std::fs::read_dir(&downloads)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.to_string_lossy().ends_with("--Example.pkg"))
        .unwrap();
    let other = cached
        .to_string_lossy()
        .replace("--Example.pkg", "--Old.pkg");
    std::fs::copy(&cached, other).unwrap();
    let forced = fetch_casks(&fixture, &["--force", "app"]);
    assert!(forced.status.success(), "{}", stderr(&forced));
    assert!(
        stderr(&forced).contains("Downloaded to:"),
        "{}",
        stderr(&forced)
    );
    assert_eq!(served.load(Ordering::SeqCst), 2);
}

#[test]
fn qualified_cask_uses_local_checkout_when_api_is_disabled() {
    let fixture = cached_app();
    fixture.cask("app", "1.0");
    tap_pkg(&fixture, "homebrew/homebrew-cask", "app", "3.0");
    let reinstall = fixture
        .command()
        .env("HOMEBREW_NO_INSTALL_FROM_API", "1")
        .args(["reinstall", "--dry-run", "--cask", "homebrew/cask/app"])
        .output()
        .unwrap();
    assert!(reinstall.status.success(), "{}", stderr(&reinstall));
    assert!(
        stdout(&reinstall).contains("app 3.0"),
        "{}",
        stdout(&reinstall)
    );

    let fetch = fixture
        .command()
        .env("HOMEBREW_NO_INSTALL_FROM_API", "1")
        .env("HOMEBREW_CASK_OPTS", "--no-quarantine")
        .args(["fetch", "--cask", "homebrew/cask/app"])
        .output()
        .unwrap();
    assert!(fetch.status.success(), "{}", stderr(&fetch));
    let link = fixture.root.join("cache/Cask/app--3.0.pkg");
    assert_eq!(std::fs::read(link).unwrap(), PKG);
}

#[test]
fn fetch_casks_respects_tap_trust_and_installed_sources() {
    let fixture = cached_pkg(PAYLOAD);
    let checksum = ferment_core::sha256_hex(PKG);
    tap_pkg(&fixture, "acme/homebrew-tools", "widget", "1.0");
    tap_pkg(&fixture, "other/homebrew-tools", "widget", "2.0");
    let denied = fetch_casks(&fixture, &["acme/tools/widget"]);
    assert_eq!(denied.status.code(), Some(1));
    assert!(
        stderr(&denied).contains("untrusted tap"),
        "{}",
        stderr(&denied)
    );
    let trust = fixture.root.join("home/.homebrew");
    std::fs::create_dir_all(&trust).unwrap();
    std::fs::write(
        trust.join("trust.json"),
        r#"{"trustedcasks":["acme/tools/widget","other/tools/widget"]}"#,
    )
    .unwrap();
    fixture.cask("widget", "0.9");
    std::fs::write(
        fixture
            .prefix()
            .join("Caskroom/widget/.metadata/INSTALL_RECEIPT.json"),
        r#"{"source":{"tap":"Acme/homebrew-tools"}}"#,
    )
    .unwrap();
    // A bare token names the installed tap cask; every spelling is one fetch.
    let trusted = fetch_casks(
        &fixture,
        &[
            "acme/tools/widget",
            "widget",
            "acme/homebrew-tools/widget",
            "Acme/Tools/Widget",
        ],
    );
    assert!(trusted.status.success(), "{}", stderr(&trusted));
    assert_eq!(stderr(&trusted).matches(&checksum).count(), 1);

    // The same token from a second tap is a distinct request.
    let both = fetch_casks(&fixture, &["acme/tools/widget", "other/tools/widget"]);
    assert!(both.status.success(), "{}", stderr(&both));
    assert_eq!(stderr(&both).matches(&checksum).count(), 2);
    for version in ["1.0", "2.0"] {
        let link = fixture
            .root
            .join(format!("cache/Cask/widget--{version}.pkg"));
        assert_eq!(std::fs::read(link).unwrap(), PKG);
    }
}

#[test]
fn fetch_cask_validates_arguments_and_checksum_policy() {
    let mut payload: serde_json::Value = serde_json::from_str(PAYLOAD).unwrap();
    payload["casks"]["app"]["sha256"] = serde_json::json!(":no_check");
    let fixture = Fixture::with_payload(&payload.to_string());
    let missing = fixture.run(&["fetch", "--cask"]);
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("requires at least 1 cask argument"));
    for other in ["--formula", "--deps", "--force-bottle"] {
        let invalid = fixture.run(&["fetch", "--casks", other, "app"]);
        assert!(!invalid.status.success());
        assert!(
            stderr(&invalid).contains(&format!(
                "Options --cask and {other} are mutually exclusive"
            )),
            "{}",
            stderr(&invalid)
        );
    }
    let denied = fixture
        .command()
        .env("HOMEBREW_CASK_OPTS", "--require-sha")
        .args(["fetch", "--cask", "app"])
        .output()
        .unwrap();
    assert_eq!(denied.status.code(), Some(1));
    assert!(
        stderr(&denied).contains("--require-sha"),
        "{}",
        stderr(&denied)
    );
    assert!(!fixture.root.join("cache/downloads").exists());
}

#[test]
fn list_prints_one_name_per_line_and_fails_for_missing_versions() {
    let fixture = Fixture::new();
    fixture.keg("foo", "1.2_1", true, true, &["libbar"]);
    fixture.keg("libbar", "2.0", true, false, &[]);
    fixture.cask("app", "2.0");
    assert_eq!(stdout(&fixture.run(&["list"])), "foo\nlibbar\napp\n");
    assert_eq!(
        stdout(&fixture.run(&["list", "--versions"])),
        "foo 1.2_1\nlibbar 2.0\napp 2.0\n"
    );
    let missing = fixture.run(&["list", "--versions", "foo", "nosuch"]);
    assert_eq!(stdout(&missing), "foo 1.2_1\n");
    assert_eq!(missing.status.code(), Some(1));
    let json = stdout(&fixture.run(&["list", "--versions", "--json"]));
    assert!(
        json.starts_with(
            r#"{"formulae":[{"name":"foo","versions":["1.2_1"],"linked_version":"1.2_1""#
        ),
        "{json}"
    );
}

#[test]
fn outdated_reports_older_kegs_and_exits_one_for_named_hits() {
    let fixture = Fixture::new();
    fixture.keg("foo", "1.1", true, true, &["libbar"]);
    fixture.keg("libbar", "2.0", true, false, &[]);
    fixture.cask("app", "1.0");
    let all = fixture.run(&["outdated"]);
    assert_eq!(stdout(&all), "foo\napp\n");
    assert_eq!(all.status.code(), Some(0));
    let verbose = fixture.run(&["outdated", "--verbose"]);
    assert_eq!(stdout(&verbose), "foo (1.1) < 1.2_1\napp (1.0) != 2.0\n");
    let named = fixture.run(&["outdated", "foo"]);
    assert_eq!(named.status.code(), Some(1));
    let current = fixture.run(&["outdated", "libbar"]);
    assert_eq!(current.status.code(), Some(0));
    let json: serde_json::Value =
        serde_json::from_slice(&fixture.run(&["outdated", "--json=v2"]).stdout).unwrap();
    assert_eq!(
        json["formulae"][0]["installed_versions"],
        serde_json::json!(["1.1"])
    );
    assert_eq!(json["casks"][0]["current_version"], "2.0");
    fixture.pin("foo", "1.1");
    assert_eq!(
        stdout(&fixture.run(&["outdated", "-v", "--formula"])),
        "foo (1.1) < 1.2_1 [pinned at 1.1]\n"
    );
    assert_eq!(
        stdout(&fixture.run(&["list", "--pinned", "--versions"])),
        "foo 1.1\n"
    );
}

#[test]
fn greedy_latest_lists_upgrade_candidates_without_downloading() {
    let (url, served) = serve(PKG);
    let mut payload: serde_json::Value = serde_json::from_str(PAYLOAD).unwrap();
    payload["casks"]["app"] = serde_json::json!({
        "version": "latest", "auto_updates": true, "url_args": [url], "sha256": ":no_check",
        "raw_artifacts": [[":app", ["App.app"]]]
    });
    payload["casks"]["gone"] = payload["casks"]["app"].clone();
    payload["casks"]["behind"] = payload["casks"]["app"].clone();
    payload["casks"]["gone"]["disable_args"] =
        serde_json::json!({":date":"2000-01-01", ":because":":unmaintained"});
    let fixture = Fixture::with_payload(&payload.to_string());
    fixture.cask("app", "latest");
    fixture.cask("gone", "latest");
    let checksum = fixture
        .prefix()
        .join("Caskroom/app/.metadata/LATEST_DOWNLOAD_SHA256");
    std::fs::write(&checksum, ferment_core::sha256_hex(PKG)).unwrap();

    for flag in ["--greedy", "--greedy-latest"] {
        let list = fixture.run(&["outdated", "--cask", flag]);
        assert!(list.status.success(), "{}", stderr(&list));
        assert_eq!(stdout(&list), "app\n");
        let plan = fixture.run(&["upgrade", "--dry-run", "--cask", flag]);
        assert!(plan.status.success(), "{}", stderr(&plan));
        assert!(stdout(&plan).contains("app latest -> latest"));
        assert!(!stdout(&plan).contains("gone"));
    }
    assert_eq!(
        stdout(&fixture.run(&["outdated", "--greedy-auto-updates"])),
        ""
    );
    assert_eq!(fixture.run(&["outdated", "app"]).status.code(), Some(0));
    let verbose = fixture.run(&["outdated", "-v", "--greedy-latest"]);
    assert_eq!(
        stdout(&verbose),
        "app (latest) [checksum checked on upgrade]\n"
    );
    let named = fixture.run(&["outdated", "-g", "app", "--json=v2"]);
    assert_eq!(named.status.code(), Some(1));
    let json: serde_json::Value = serde_json::from_slice(&named.stdout).unwrap();
    assert_eq!(json["casks"][0]["current_version"], "latest");
    assert_eq!(
        json["casks"][0]["installed_versions"],
        serde_json::json!(["latest"])
    );
    assert_eq!(served.load(Ordering::SeqCst), 0);

    // The upgrade itself compares the download with the saved checksum.
    let upgrade = fixture
        .command()
        .env("HOMEBREW_NO_SUDO", "1")
        .env("HOMEBREW_CASK_OPTS", "--no-quarantine")
        .args(["upgrade", "--cask", "--greedy-latest"])
        .output()
        .unwrap();
    assert!(upgrade.status.success(), "{}", stderr(&upgrade));
    assert!(
        stderr(&upgrade).contains("Not upgrading app"),
        "{}",
        stderr(&upgrade)
    );
    assert_eq!(served.load(Ordering::SeqCst), 1);

    // A previously versioned cask can switch to :latest in the index.
    fixture.cask("behind", "1.0");
    let selected = fixture.run_env(
        &["outdated", "-v"],
        "HOMEBREW_UPGRADE_GREEDY_CASKS",
        "behind",
    );
    assert_eq!(stdout(&selected), "behind (1.0) != latest\n");
}

/// brew's `Cask#outdated_version` for `auto_updates` casks: a cask with one
/// app is outdated only while that app is behind, also with `--greedy`;
/// other `auto_updates` casks only with `--greedy`.
#[test]
fn auto_updates_casks_follow_the_app_version() {
    let fixture = Fixture::new();
    // The app updated itself to the cask's version 3.0.
    fixture.app_cask(
        "selfupd",
        "2.0",
        serde_json::json!([{"app": ["Selfupd.app"]}]),
        "Selfupd.app",
        "3.0",
    );
    // An app with a pkg is still checked (brew counts only the apps).
    fixture.app_cask(
        "helper",
        "2.0",
        serde_json::json!([{"app": ["Helper.app"]}, {"pkg": ["Helper.pkg"]}]),
        "Helper.app",
        "2.0",
    );
    fixture.cask("pkgonly", "2.0");
    // Installed before brew wrote cask receipts: the record names the app.
    fixture.app_cask("behind", "2.0", serde_json::json!([]), "Behind.app", "2.5");
    std::fs::remove_file(
        fixture
            .prefix()
            .join("Caskroom/behind/.metadata/INSTALL_RECEIPT.json"),
    )
    .unwrap();
    std::fs::create_dir_all(fixture.prefix().join("var/homebrew/pinned_casks")).unwrap();
    std::os::unix::fs::symlink(
        "../../../Caskroom/helper/2.0",
        fixture.prefix().join("var/homebrew/pinned_casks/helper"),
    )
    .unwrap();
    let outdated = |output: Output| -> Vec<(String, bool)> {
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        json["casks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|cask| {
                (
                    cask["name"].as_str().unwrap().to_owned(),
                    cask["pinned"].as_bool().unwrap(),
                )
            })
            .collect()
    };
    let behind = ("behind".to_owned(), false);
    let helper = ("helper".to_owned(), true);
    let pkgonly = ("pkgonly".to_owned(), false);
    let plain = ["outdated", "--cask", "--json=v2"];
    let greedy = ["outdated", "--cask", "--json=v2", "--greedy"];
    assert_eq!(
        outdated(fixture.run(&plain)),
        [behind.clone(), helper.clone()]
    );
    assert_eq!(
        outdated(fixture.run(&greedy)),
        [behind.clone(), helper.clone(), pkgonly.clone()]
    );
    let opt_out = "HOMEBREW_NO_UPGRADE_AUTO_UPDATES_CASKS";
    assert!(outdated(fixture.run_env(&plain, opt_out, "1")).is_empty());
    assert_eq!(
        outdated(fixture.run_env(&greedy, opt_out, "1")),
        [behind, helper, pkgonly]
    );
    // `fm upgrade` uses the same rule, and leaves out the pinned cask.
    let upgrade = fixture.run(&["upgrade", "--cask", "--greedy", "--dry-run"]);
    assert!(
        stdout(&upgrade).ends_with("pkgonly 2.0 -> 3.0\n"),
        "{}",
        stdout(&upgrade)
    );
    assert!(stdout(&upgrade).contains("behind 2.0 -> 3.0\n"));
    assert!(!stdout(&upgrade).contains("selfupd"));
    // `fm install` upgrades an installed cask, so it skips it the same way.
    for command in ["upgrade", "install"] {
        let named = fixture
            .command()
            .env("HOMEBREW_NO_SUDO", "1")
            .args([command, "--cask", "--dry-run", "selfupd"])
            .output()
            .unwrap();
        assert!(
            stderr(&named).contains(
                "Not upgrading selfupd, no newer app version was detected. To install 3.0 anyway, run `fm reinstall --cask selfupd`"
            ),
            "{command}: {}",
            stderr(&named)
        );
        assert!(!stdout(&named).contains("selfupd"), "{}", stdout(&named));
    }
}

fn self_updated_app(short: &str) -> Fixture {
    let fixture = Fixture::new();
    fixture.app_cask(
        "selfupd",
        "2.0",
        serde_json::json!([{"app": ["Selfupd.app"]}]),
        "Selfupd.app",
        short,
    );
    std::os::unix::fs::symlink(
        fixture.root.join("Applications/Selfupd.app"),
        fixture.prefix().join("Caskroom/selfupd/2.0/Selfupd.app"),
    )
    .unwrap();
    fixture
}

#[test]
fn tab_refresh_names_only_receipts_and_is_idempotent() {
    use serde_json::{Value, json};
    use std::fs;

    let fixture = self_updated_app("3.1");
    fixture.keg("selfupd", "1", true, false, &[]);
    let keg = fixture
        .prefix()
        .join("Cellar/selfupd/1/INSTALL_RECEIPT.json");
    let original = fs::read(&keg).unwrap();
    let root = fixture.prefix().join("Caskroom/selfupd");
    let app = fixture.root.join("Applications/Selfupd.app");
    let app_id = app.metadata().unwrap().ino();
    let stage = root.join("2.0").metadata().unwrap().ino();
    let listing = fixture.run(&["outdated", "--greedy"]);
    assert!(listing.status.success() && !stdout(&listing).contains("selfupd"));
    let output = fixture.run(&[
        "tab",
        "--refresh",
        "--cask",
        "--json",
        "selfupd",
        "homebrew/cask/selfupd",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report,
        json!({"casks":[{"token":"selfupd","status":"refreshed","before":"2.0","after":"3.0"}]})
    );
    assert_eq!(app.metadata().unwrap().ino(), app_id);
    assert_eq!(root.join("3.0").metadata().unwrap().ino(), stage);
    assert!(root.join("3.0/Selfupd.app").is_symlink());
    let receipt = root.join(".metadata/INSTALL_RECEIPT.json");
    let id = receipt.metadata().unwrap().ino();
    let saved: Value = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
    assert_eq!(saved["source"]["version"], "3.0");
    let again = fixture.run(&["tab", "--refresh", "--cask", "selfupd", "--agent"]);
    let reply: Value = serde_json::from_slice(&again.stdout).unwrap();
    assert!(again.status.success() && reply["ok"] == true, "{reply}");
    assert_eq!(
        reply["data"]["casks"][0],
        json!({"token":"selfupd","status":"current","version":"3.0"})
    );
    // A readable plist without a version also fails the app check.
    let plist = app.join("Contents/Info.plist");
    let contents = fs::read(&plist).unwrap();
    fs::write(&plist, r#"<plist version="1.0"><dict/></plist>"#).unwrap();
    let retry = fixture.run(&["tab", "--refresh", "--cask", "--json", "selfupd"]);
    let report: Value = serde_json::from_slice(&retry.stdout).unwrap();
    assert_eq!(report["casks"][0]["status"], "skipped");
    fs::write(plist, contents).unwrap();

    // A previous exchange may have published the receipt but left its
    // bridge behind. A retry must not call that a clean installation.
    std::os::unix::fs::symlink("2.0", root.join("2.0")).unwrap();
    let retry = fixture.run(&["tab", "--refresh", "--cask", "--json", "selfupd"]);
    let report: Value = serde_json::from_slice(&retry.stdout).unwrap();
    assert_eq!(report["casks"][0]["status"], "skipped");
    assert!(root.join("2.0").is_symlink());
    assert_eq!(receipt.metadata().unwrap().ino(), id);
    assert_eq!(fs::read(keg).unwrap(), original);
    assert!(!fixture.root.join("cache/downloads").exists());
}

#[test]
fn tab_refresh_respects_the_installed_language_and_requested_source() {
    use serde_json::{Value, json};
    use std::fs;

    let catalog = PAYLOAD.replace(
        r#""names":["Selfupd"]"#,
        r#""names":["Selfupd"],"language_variations":[{":languages":["de"],":value":"de",":overrides":{"version":"3.1"}}]"#,
    );
    let fixture = Fixture::with_payload(&catalog);
    fixture.app_cask(
        "selfupd",
        "2.0",
        json!([{"app":["Selfupd.app"]}]),
        "Selfupd.app",
        "3.1",
    );
    let root = fixture.prefix().join("Caskroom/selfupd");
    std::os::unix::fs::symlink(
        fixture.root.join("Applications/Selfupd.app"),
        root.join("2.0/Selfupd.app"),
    )
    .unwrap();
    let config = root.join(".metadata/config.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    saved["explicit"]["languages"] = json!(["de"]);
    fs::write(config, saved.to_string()).unwrap();
    let args = [
        "tab",
        "--refresh",
        "--cask",
        "--json",
        "homebrew/cask/selfupd",
    ];
    // When a local definition was explicitly requested, never use the
    // unrelated API entry just because the checkout is missing.
    let local = fixture.run_env(&args, "HOMEBREW_NO_INSTALL_FROM_API", "1");
    let response: Value = serde_json::from_slice(&local.stdout).unwrap();
    assert_eq!(response["casks"][0]["status"], "skipped");
    let output = fixture.run_env(&args, "HOMEBREW_CASK_OPTS", "--language=en");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["casks"][0]["after"], "3.1");
    assert!(root.join("3.1/Selfupd.app").is_symlink());
}

#[test]
fn tab_expectations_never_fall_back_to_the_writable_index() {
    use std::io::Write as _;
    use std::process::Stdio;
    let f = self_updated_app("3.1");
    let tab = f
        .prefix()
        .join("Caskroom/selfupd/.metadata/INSTALL_RECEIPT.json");
    let before = std::fs::read(&tab).unwrap();
    let input = serde_json::json!({"token":"selfupd","from":"2.0","version":"3.0","build":"123",
            "app":"Selfupd.app","team_id":"ABCD123456","bundle_id":"org.example.app"});
    for plan in [
        input.to_string(),
        String::from("{}"),
        String::from("private-invalid-text"),
    ] {
        let mut child = f
            .command()
            .args([
                "tab",
                "--refresh",
                "--cask",
                "--json",
                "--expect-stdin",
                "selfupd",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(plan.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(!out.status.success());
        assert!(!stdout(&out).contains(&plan) && !stderr(&out).contains(&plan));
        let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["casks"][0]["status"], "error");
    }
    for names in [&["selfupd", "other"][..], &["acme/tools/selfupd"]] {
        assert!(
            !f.command()
                .args(["tab", "--refresh", "--cask", "--expect-stdin"])
                .args(names)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    assert_eq!(std::fs::read(tab).unwrap(), before);
}

#[test]
fn tab_refresh_checks_all_arguments_before_writing() {
    let fixture = self_updated_app("3.0");
    let receipt = fixture
        .prefix()
        .join("Caskroom/selfupd/.metadata/INSTALL_RECEIPT.json");
    let original = std::fs::read(&receipt).unwrap();
    for suffix in [
        &[][..],
        &["selfupd", "--installed-on-request"],
        &["selfupd", "--no-installed-on-request"],
        &["selfupd", "--formula"],
        &["selfupd", "--force"],
        &["selfupd", "--dry-run"],
        &["selfupd", "../escape"],
        &["selfupd", "a/homebrew-/b"],
        &["selfupd", "--", "-x"],
        &["selfupd", "bad\nname"],
        &["selfupd", "homebrew/cask/selfupd", "other/tools/selfupd"],
    ] {
        let output = fixture
            .command()
            .args(["tab", "--refresh", "--cask"])
            .args(suffix)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{suffix:?}");
    }
    for args in [
        &["tab", "--refresh", "selfupd"][..],
        &["tab", "--installed-on-request", "--json", "selfupd"],
    ] {
        assert!(!fixture.run(args).status.success(), "{args:?}");
    }
    let help = fixture.run(&["tab", "--refresh", "--cask", "selfupd", "--help"]);
    assert!(help.status.success() && stdout(&help).contains("--refresh"));
    assert_eq!(std::fs::read(receipt).unwrap(), original);
}

#[test]
fn tab_refresh_does_not_download_or_upgrade_in_a_mixed_batch() {
    use serde_json::{Value, json};
    use std::fs;

    let (url, requests) = serve(b"not an installer");
    let fixture = Fixture::with_payload(&PAYLOAD.replace("https://b.example/B-3.0.zip", &url));
    for (token, name, version) in [
        ("behind", "Behind.app", "2.0"),
        ("selfupd", "Selfupd.app", "3.0"),
    ] {
        fixture.app_cask(token, "2.0", json!([{"app":[name]}]), name, version);
        std::os::unix::fs::symlink(
            fixture.root.join("Applications").join(name),
            fixture
                .prefix()
                .join("Caskroom")
                .join(token)
                .join("2.0")
                .join(name),
        )
        .unwrap();
    }
    let old = fixture
        .prefix()
        .join("Caskroom/behind/.metadata/INSTALL_RECEIPT.json");
    let saved = fs::read(&old).unwrap();
    let output = fixture.run(&[
        "tab",
        "--cask",
        "--refresh",
        "--json",
        "missing",
        "behind",
        "selfupd",
    ]);
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = &report["casks"];
    assert_eq!(
        rows[0],
        json!({"token":"missing","status":"error","reason":"not_found"})
    );
    assert_eq!(rows[1]["status"], "skipped");
    assert_eq!(rows[2]["status"], "refreshed");
    assert_eq!(fs::read(&old).unwrap(), saved);
    fs::remove_dir_all(fixture.root.join("cache/api")).unwrap();
    let output = fixture.run_env(
        &["tab", "--refresh", "--cask", "behind", "--agent"],
        "HOMEBREW_API_DOMAIN",
        &url,
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!output.status.success() && report["ok"] == false);
    assert_eq!(report["data"]["casks"][0]["status"], "error");
    assert_eq!(fs::read(old).unwrap(), saved);
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert!(!fixture.root.join("cache/downloads").exists());
}

#[test]
fn self_update_refreshes_during_a_real_upgrade_or_install() {
    for args in [
        &["upgrade", "--cask"][..],
        &["upgrade", "--cask", "selfupd"],
        &["install", "--cask", "selfupd"],
    ] {
        let fixture = self_updated_app("3.1");
        let prefix = fixture.prefix();
        let root = prefix.join("Caskroom/selfupd");
        let receipt = root.join(".metadata/INSTALL_RECEIPT.json");
        let original = std::fs::read(&receipt).unwrap();
        for read in [
            &["outdated", "--greedy", "--cask"][..],
            &["list", "--cask", "--versions"],
            &["info", "--cask", "--json=v2", "selfupd"],
            &["upgrade", "--cask", "--dry-run"],
            &["upgrade", "--cask", "--dry-run", "selfupd"],
        ] {
            let output = fixture.run(read);
            assert!(output.status.success(), "{read:?}: {}", stderr(&output));
            assert_eq!(std::fs::read(&receipt).unwrap(), original);
        }
        let output = fixture.run_env(
            &["install", "--cask", "selfupd"],
            "HOMEBREW_NO_INSTALL_UPGRADE",
            "1",
        );
        assert!(output.status.success(), "{}", stderr(&output));
        assert_eq!(std::fs::read(&receipt).unwrap(), original);

        let output = fixture.run_env(args, "HOMEBREW_NO_UPGRADE_AUTO_UPDATES_CASKS", "1");
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert!(
            root.join("3.0/Selfupd.app").is_symlink(),
            "{args:?}: {}",
            stdout(&output)
        );
        assert!(!root.join("2.0").exists());
        assert!(!root.join(".metadata/2.0").exists());
        assert!(
            root.join(".metadata/3.0/20260101000000.000/Casks/selfupd.json")
                .is_file()
        );
        let updated = std::fs::read(&receipt).unwrap();
        let tab: serde_json::Value = serde_json::from_slice(&updated).unwrap();
        assert_eq!(tab["source"]["version"], "3.0");
        assert_eq!(
            stdout(&fixture.run(&["list", "--versions", "--cask"])),
            "selfupd 3.0\n"
        );
        assert!(fixture.run(args).status.success());
        assert_eq!(std::fs::read(&receipt).unwrap(), updated);
    }
}

#[test]
fn self_update_matches_install_actions_and_refreshes_uninstall_steps() {
    use serde_json::{Value, json};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let mut payload: Value = serde_json::from_str(PAYLOAD).unwrap();
    let cask = &mut payload["casks"]["helper"];
    cask["version"] = json!("3.0,300");
    cask["raw_artifacts"] = json!([
        [":app", ["Helper.app"]], [":binary", ["bin/example"]],
        [":pkg", ["Helper.pkg"]], [":zap", {":trash": "~/new-cache"}],
        [":uninstall", {":delete": "~/new-file"}]
    ]);
    let fixture = Fixture::with_payload(&payload.to_string());
    let app = fixture.root.join("Applications/Helper.app");
    let bin = fixture.prefix().join("bin/example");
    let root = fixture.prefix().join("Caskroom/helper");
    let metadata = root.join(".metadata");
    let file = "20260101000000.000/Casks/helper.json";
    let receipt = metadata.join("INSTALL_RECEIPT.json");
    let original = json!([{"app":["Helper.app"]},{"binary":["bin/example"]},{"zap":[{"trash":"~/old-cache"}]}]);
    fixture.app_cask("helper", "2.0,200", original, "Helper.app", "3.0");
    let plist = app.join("Contents/Info.plist");
    let data = fs::read_to_string(&plist).unwrap().replace(
        "</dict>",
        "<key>CFBundleVersion</key><string>PS-300</string></dict>",
    );
    fs::write(&plist, &data).unwrap();
    let staged = root.join("2.0,200");
    fs::create_dir_all(staged.join("bin")).unwrap();
    fs::write(staged.join("bin/example"), "installed binary").unwrap();
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    symlink("../Caskroom/helper/2.0,200/bin/example", &bin).unwrap();
    symlink(&app, staged.join("Helper.app")).unwrap();
    let saved = json!({"artifacts":[
        {"app":["Helper.app"],"target":app}, {"pkg":["Helper.pkg"]},
        {"binary":["bin/example"],"target":bin}, {"zap":[{"trash":"~/old-cache"}]}
    ]});
    fs::write(metadata.join("2.0,200").join(file), saved.to_string()).unwrap();
    let read = |p: &Path| serde_json::from_slice::<Value>(&fs::read(p).unwrap()).unwrap();
    let mut tab = read(&receipt);
    tab["time"] = json!(12345);
    tab["installed_on_request"] = json!(false);
    tab["runtime_dependencies"] = json!({"formula":[{"full_name":"libbar","version":"1.0"}]});
    tab["source"]["bundle_short_version"] = json!("2.0");
    tab["source"]["bundle_version"] = json!("200");
    tab["source"]["custom"] = json!("keep");
    fs::write(&receipt, tab.to_string()).unwrap();
    fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
    let stage_inode = fs::metadata(&staged).unwrap().ino();
    let config = fs::read(metadata.join("config.json")).unwrap();
    let args = ["upgrade", "--greedy", "--cask", "helper"];
    let run = || fixture.run(&args);

    // A dangling user link is neither proof of ownership nor an upgrade error.
    let old_link = fs::read_link(&bin).unwrap();
    fs::remove_file(&bin).unwrap();
    symlink("missing-user-link", &bin).unwrap();
    let skipped = run();
    assert!(skipped.status.success(), "{}", stderr(&skipped));
    assert_eq!(read(&receipt), tab);
    assert_eq!(fs::read_link(&bin).unwrap(), Path::new("missing-user-link"));
    fs::remove_file(&bin).unwrap();
    symlink(old_link, &bin).unwrap();

    let output = run();
    assert!(output.status.success(), "{}", stderr(&output));
    let new = root.join("3.0,300");
    assert!(new.is_dir(), "{} {}", stdout(&output), stderr(&output));
    assert!(!staged.is_symlink() && !staged.exists());
    assert_eq!(fs::metadata(&new).unwrap().ino(), stage_inode);
    assert_eq!(fs::read_to_string(&bin).unwrap(), "installed binary");
    assert_eq!(
        fs::read_link(&bin).unwrap(),
        Path::new("../Caskroom/helper/3.0,300/bin/example")
    );
    assert_eq!(fs::read_to_string(&plist).unwrap(), data);
    assert_eq!(fs::read(metadata.join("config.json")).unwrap(), config);
    assert_eq!(fs::metadata(&receipt).unwrap().mode() & 0o777, 0o600);
    let after = read(&receipt);
    assert_eq!(after["source"]["version"], "3.0,300");
    assert_eq!(after["source"]["custom"], "keep");
    assert!(after["source"].get("bundle_short_version").is_none());
    assert!(after["source"].get("bundle_version").is_none());
    for field in ["time", "installed_on_request", "runtime_dependencies"] {
        assert_eq!(after[field], tab[field]);
    }
    assert_eq!(
        after["uninstall_artifacts"],
        json!([
            {"uninstall":[{"delete":"~/new-file"}]}, {"app":["Helper.app"]},
            {"binary":["bin/example"]},{"zap":[{"trash":"~/new-cache"}]}
        ])
    );
    let definition = read(&metadata.join("3.0,300").join(file));
    let actions = definition["artifacts"].as_array().unwrap();
    assert!(actions.contains(&json!({"pkg":["Helper.pkg"]})));
    assert!(actions.contains(&json!({"binary":["bin/example"],"target":bin})));
    assert!(actions.contains(&json!({"zap":[{"trash":"~/new-cache"}]})));
    assert!(!fixture.root.join("cache/downloads").exists());
    assert!(run().status.success());
    assert_eq!(read(&receipt), after);

    // Another catalog must be able to use what the first refresh wrote.
    payload["casks"]["helper"]["version"] = json!("3.1,310");
    let next = Fixture::with_payload(&payload.to_string());
    fs::write(
        &plist,
        data.replace("3.0", "3.1").replace("PS-300", "PS-310"),
    )
    .unwrap();
    let output = fixture
        .command()
        .env("HOMEBREW_CACHE", next.root.join("cache"))
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(read(&receipt)["source"]["version"], "3.1,310");
    assert_eq!(
        fs::metadata(root.join("3.1,310")).unwrap().ino(),
        stage_inode
    );
    assert_eq!(fs::read_to_string(bin).unwrap(), "installed binary");
    assert!(!new.exists());
    assert!(!next.root.join("cache/downloads").exists());
}

#[test]
fn self_update_skips_ambiguous_or_unowned_installations() {
    use serde_json::{Value, json};
    use std::fs;
    use std::os::unix::fs::symlink;

    for case in [
        "pin",
        "version",
        "occupied",
        "backup",
        "bridge",
        "metadata",
        "caskfile",
        "redirect",
        "broken",
        "readonly",
        "missing",
        "extra",
        "moved",
        "app",
        "duplicate",
        "pkg",
        "flight",
    ] {
        let fixture = self_updated_app("3.0");
        let root = fixture.prefix().join("Caskroom/selfupd");
        let metadata = root.join(".metadata");
        let file = metadata.join("2.0/20260101000000.000/Casks/selfupd.json");
        let receipt = metadata.join("INSTALL_RECEIPT.json");
        let app = fixture.root.join("Applications/Selfupd.app");
        let mut tab: Value = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        let mut saved = json!({"artifacts":[{"app":["Selfupd.app"], "target":app}]});
        match case {
            "pin" => {
                let pins = fixture.prefix().join("var/homebrew/pinned_casks");
                fs::create_dir_all(&pins).unwrap();
                symlink("missing", pins.join("selfupd")).unwrap();
            }
            "version" => tab["source"]["version"] = "1.0".into(),
            "occupied" => symlink("missing", root.join("3.0")).unwrap(),
            "backup" => fs::create_dir(root.join("2.0.upgrading")).unwrap(),
            "bridge" => symlink("2.0", root.join("1.0")).unwrap(),
            "metadata" => fs::create_dir(metadata.join("3.0")).unwrap(),
            "caskfile" => saved = json!(null),
            "redirect" => {
                let external = fixture.root.join("external");
                fs::rename(&metadata, &external).unwrap();
                symlink(&external, &metadata).unwrap();
            }
            "broken" => {
                let link = root.join("2.0/Selfupd.app");
                fs::remove_file(&link).unwrap();
                symlink("missing", link).unwrap();
            }
            "missing" => fs::remove_file(root.join("2.0/Selfupd.app")).unwrap(),
            "extra" => fs::write(metadata.join("notes"), "keep").unwrap(),
            "moved" => saved["artifacts"][0]["target"] = json!(fixture.root.join("Elsewhere.app")),
            "app" => {
                fs::create_dir_all(fixture.root.join("Applications/Other.app/Contents")).unwrap();
                fs::copy(
                    app.join("Contents/Info.plist"),
                    fixture
                        .root
                        .join("Applications/Other.app/Contents/Info.plist"),
                )
                .unwrap();
                tab["uninstall_artifacts"] = json!([{"app":["Other.app"]}]);
            }
            "duplicate" => {
                saved["artifacts"] = json!([saved["artifacts"][0], saved["artifacts"][0]])
            }
            "pkg" => saved["artifacts"] = json!([saved["artifacts"][0],{"pkg":["Old.pkg"]}]),
            "flight" => tab["uninstall_flight_blocks"] = true.into(),
            "readonly" => {}
            _ => unreachable!(),
        }
        fs::write(&receipt, tab.to_string()).unwrap();
        fs::write(&file, saved.to_string()).unwrap();
        let saved_dir = file.parent().unwrap();
        let permissions = saved_dir.metadata().unwrap().permissions();
        if case == "readonly" {
            let mut mode = permissions.clone();
            mode.set_readonly(true);
            fs::set_permissions(saved_dir, mode).unwrap();
        }
        for args in [
            &["upgrade", "--cask"][..],
            &["upgrade", "--cask", "selfupd"],
            &["tab", "--refresh", "--cask", "selfupd"],
        ] {
            let output = fixture.run(args);
            assert!(output.status.success(), "{case}: {}", stderr(&output));
            // Only an explicit upgrade suggests reinstalling the cask.
            assert_eq!(
                stderr(&output).contains("fm reinstall --cask selfupd"),
                args[0] == "upgrade" && args.contains(&"selfupd"),
                "{case}: {}",
                stderr(&output)
            );
            if args[0] == "tab" {
                assert!(stdout(&output).contains("Skipping"), "{case}");
            }
            assert_eq!(
                fs::read_to_string(&receipt).unwrap(),
                tab.to_string(),
                "{case}"
            );
            assert_eq!(
                fs::read_to_string(&file).unwrap(),
                saved.to_string(),
                "{case}"
            );
            assert!(root.join("2.0").is_dir(), "{case}");
            assert!(!fixture.root.join("cache/downloads").exists(), "{case}");
        }
        if case == "readonly" {
            fs::set_permissions(saved_dir, permissions).unwrap();
        }
    }
}

#[test]
fn self_update_and_tab_share_the_cask_lock() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let fixture = self_updated_app("3.0");
    let prefix = fixture.prefix();
    let receipt = prefix.join("Caskroom/selfupd/.metadata/INSTALL_RECEIPT.json");
    let mut tab: serde_json::Value = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
    tab["installed_on_request"] = false.into();
    tab["runtime_dependencies"] = serde_json::json!({"formula":[{"full_name":"libbar"}]});
    fs::write(&receipt, tab.to_string()).unwrap();
    let initial = fs::read(&receipt).unwrap();
    let locks = prefix.join("var/homebrew/locks");
    fs::create_dir_all(&locks).unwrap();
    let lock = locks.join("selfupd.cask.lock");
    let held = fs::File::create(&lock).unwrap();
    held.try_lock().unwrap();
    let upgrade = ["upgrade", "--cask"];
    let tab = ["tab", "--cask", "--installed-on-request", "selfupd"];
    let refresh = ["tab", "--refresh", "--cask", "selfupd"];
    for args in [&upgrade[..], &tab, &refresh] {
        let output = fixture.run(args);
        assert!(!output.status.success());
        assert!(
            stderr(&output).contains("another brew or fm process"),
            "{}",
            stderr(&output)
        );
    }
    drop(held);
    fs::remove_file(&lock).unwrap();
    symlink(&receipt, &lock).unwrap();
    assert!(!fixture.run(&upgrade).status.success());
    assert!(!fixture.run(&refresh).status.success());
    assert_eq!(fs::read(&receipt).unwrap(), initial);
    fs::remove_file(&lock).unwrap();
    let output = fixture.run(&tab);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(fixture.run(&upgrade).status.success());
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(receipt).unwrap()).unwrap();
    assert_eq!(saved["source"]["version"], "3.0");
    assert_eq!(saved["installed_on_request"], true);
}

#[test]
fn self_update_keeps_the_tap_and_uses_its_definition() {
    use serde_json::{Value, json};
    use std::fs;

    let fixture = self_updated_app("3.1");
    let tap = fixture
        .prefix()
        .join("Library/Taps/acme/homebrew-tools/Casks");
    fs::create_dir_all(&tap).unwrap();
    let file = tap.join("selfupd.rb");
    fs::write(
        &file,
        r#"cask "selfupd" do
  version "3.1"
  sha256 :no_check
  url "https://example.invalid/archive.zip"
  auto_updates true
  app "Selfupd.app"
end
"#,
    )
    .unwrap();
    let trust = fixture.root.join("home/.homebrew");
    fs::create_dir_all(&trust).unwrap();
    fs::write(
        trust.join("trust.json"),
        r#"{"trustedcasks":["acme/tools/selfupd"]}"#,
    )
    .unwrap();
    let receipt = fixture
        .prefix()
        .join("Caskroom/selfupd/.metadata/INSTALL_RECEIPT.json");
    let read = || serde_json::from_slice::<Value>(&fs::read(&receipt).unwrap()).unwrap();
    let mut tab = read();
    tab["source"]["tap"] = json!("acme/tools");
    fs::write(&receipt, tab.to_string()).unwrap();
    let before = fs::read(&receipt).unwrap();
    let mismatch = fixture.run(&["tab", "--refresh", "--cask", "homebrew/cask/selfupd"]);
    assert!(!mismatch.status.success());
    assert_eq!(fs::read(&receipt).unwrap(), before);
    // A missing local tap must not be cloned or fall back to the API cask.
    let hidden = fixture.root.join("hidden");
    let checkout = tap.parent().unwrap();
    fs::rename(checkout, &hidden).unwrap();
    let missing = fixture.run(&["tab", "--refresh", "--cask", "selfupd"]);
    assert!(missing.status.success() && stdout(&missing).contains("Skipping"));
    assert!(!checkout.exists());
    assert_eq!(fs::read(&receipt).unwrap(), before);
    fs::rename(&hidden, checkout).unwrap();
    let trust_file = trust.join("trust.json");
    fs::rename(&trust_file, &hidden).unwrap();
    let untrusted = fixture.run(&["tab", "--refresh", "--cask", "--json", "selfupd"]);
    let report: Value = serde_json::from_slice(&untrusted.stdout).unwrap();
    assert_eq!(report["casks"][0]["reason"], "untrusted");
    assert!(!untrusted.status.success(), "{}", stdout(&untrusted));
    assert_eq!(fs::read(&receipt).unwrap(), before);
    fs::rename(hidden, trust_file).unwrap();
    let output = fixture.run(&["upgrade", "--cask"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let source = &read()["source"];
    assert_eq!(source["version"], "3.1", "{}", stderr(&output));
    assert_eq!(source["tap"], "acme/tools");
    assert_eq!(source["path"], json!(file));

    // An installed tap needs no API index. Use its new version, not the
    // unrelated API cask with the same token.
    fs::remove_dir_all(fixture.root.join("cache/api")).unwrap();
    fs::write(
        &file,
        fs::read_to_string(&file).unwrap().replace("3.1", "3.2"),
    )
    .unwrap();
    let plist = fixture
        .root
        .join("Applications/Selfupd.app/Contents/Info.plist");
    fs::write(
        &plist,
        fs::read_to_string(&plist).unwrap().replace("3.1", "3.2"),
    )
    .unwrap();
    let output = fixture.run(&[
        "tab",
        "--refresh",
        "--cask",
        "ACME/homebrew-tools/selfupd",
        "--quiet",
    ]);
    assert!(
        output.status.success() && output.stdout.is_empty(),
        "{}",
        stderr(&output)
    );
    let source = &read()["source"];
    assert_eq!(source["version"], "3.2");
    assert_eq!(source["tap"], "acme/tools");
    assert_eq!(source["path"], json!(file));
}

#[test]
fn missing_lists_absent_runtime_dependencies() {
    let fixture = Fixture::new();
    fixture.keg("foo", "1.2_1", true, true, &["libbar"]);
    let output = fixture.run(&["missing"]);
    assert_eq!(stdout(&output), "libbar\n");
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("fm install --as-dependency libbar"));
    let hidden = fixture.run(&["missing", "--hide=libbar"]);
    assert_eq!(hidden.status.code(), Some(1));
    assert!(stderr(&hidden).is_empty());
}

#[test]
fn deps_uses_and_leaves_follow_the_index_and_receipts() {
    let fixture = Fixture::new();
    assert_eq!(stdout(&fixture.run(&["deps", "foo"])), "libbar\n");
    let build = fixture.run(&["deps", "--include-build", "foo"]);
    assert_eq!(stdout(&build), "buildtool\nlibbar\n");
    assert!(stderr(&build).contains("because --include-build was passed"));
    assert_eq!(
        stdout(&fixture.run(&["deps", "--tree", "foo"])),
        "foo\n└── libbar\n\n"
    );
    assert_eq!(stdout(&fixture.run(&["uses", "libbar"])), "foo\n");
    fixture.keg("foo", "1.2_1", true, true, &["libbar"]);
    fixture.keg("libbar", "2.0", true, false, &[]);
    assert_eq!(stdout(&fixture.run(&["leaves"])), "foo\n");
    assert_eq!(
        stdout(&fixture.run(&["uses", "--installed", "libbar"])),
        "foo\n"
    );
    let unknown = fixture.run(&["deps", "nosuchthing"]);
    assert_eq!(unknown.status.code(), Some(1));
    assert!(stderr(&unknown).contains("No available formula with the name \"nosuchthing\""));
}

#[test]
fn search_matches_names_and_fails_without_hits() {
    let fixture = Fixture::new();
    assert_eq!(stdout(&fixture.run(&["search", "/^lib/"])), "libbar\n");
    assert_eq!(stdout(&fixture.run(&["search", "app"])), "app\n");
    let none = fixture.run(&["search", "zzzzqq"]);
    assert_eq!(none.status.code(), Some(1));
    assert_eq!(
        stderr(&none),
        "Error: No formulae or casks found for \"zzzzqq\".\n"
    );
    assert_eq!(
        stdout(&fixture.run(&["desc", "foo-alias"])),
        "foo: Foo tool\n"
    );
}

// script(1) gives fm a real terminal while the test captures its output.
fn terminal_info(fixture: &Fixture, name: &str, emoji: bool) -> String {
    let mut command = fixture.program("script");
    #[cfg(target_os = "macos")]
    command.args(["-q", "/dev/null", env!("CARGO_BIN_EXE_fm"), "info", name]);
    #[cfg(not(target_os = "macos"))]
    command
        .env("FM_BIN", env!("CARGO_BIN_EXE_fm"))
        .env("FM_NAME", name)
        .args(["-qec", r#""$FM_BIN" info "$FM_NAME""#, "/dev/null"]);
    if !emoji {
        command.env("HOMEBREW_NO_EMOJI", "1");
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    stdout(&output)
}

#[test]
fn info_marks_outdated_dependencies_only_on_a_terminal() {
    let fixture = Fixture::new();
    fixture.keg("libbar", "1.0", true, false, &[]);
    let text = terminal_info(&fixture, "foo", true);
    assert!(text.contains("Required (1): libbar ↑"), "{text}");
    fixture.keg("foo", "1.2_1", true, true, &["libbar"]);
    let text = terminal_info(&fixture, "foo", false);
    assert!(text.contains("Required (1): libbar (upgradable)"), "{text}");
    let piped = stdout(&fixture.run(&["info", "foo"]));
    assert!(piped.contains("Required (1): libbar\n"), "{piped}");

    fixture.keg("libbar", "2.0", true, false, &[]);
    let text = terminal_info(&fixture, "foo", true);
    assert!(text.contains("Required (1): libbar ✔"), "{text}");
}

#[test]
fn info_checks_the_resolved_dependency_and_the_installed_requirements() {
    let mut payload: serde_json::Value = serde_json::from_str(PAYLOAD).unwrap();
    payload["formula_aliases"]["bar-alias"] = "libbar".into();
    payload["formulae"]["foo"]["stable_dependencies"] =
        serde_json::json!(["bar-alias", "lonely", {"buildtool": ":optional"}]);
    let fixture = Fixture::with_payload(&payload.to_string());
    fixture.keg("foo", "1.0", true, true, &[]);
    fixture.keg("libbar", "1.0", true, false, &[]);
    fixture.keg("buildtool", "1.0", true, false, &[]);
    set_tap(&fixture, "buildtool", "1.0", "acme/tools");
    let text = terminal_info(&fixture, "foo", true);
    assert!(
        text.lines()
            .any(|l| l.ends_with("Required (2): bar-alias ↑, lonely")),
        "{text}"
    );
    assert!(text.contains("Optional (1): buildtool ✔"), "{text}");
    fixture.keg("foo", "1.1", true, true, &["homebrew/core/lonely"]);
    let text = terminal_info(&fixture, "foo", true);
    assert!(
        text.contains("Required (2): bar-alias ↑, lonely ✘"),
        "{text}"
    );
}

#[test]
fn info_uses_only_cached_core_versions_for_a_tap_formula() {
    let fixture = Fixture::new();
    let dir = fixture
        .prefix()
        .join("Library/Taps/acme/homebrew-tools/Formula");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("widget.rb"),
        r#"class Widget < Formula
  url "https://widget.example/widget-1.0.tar.gz"
  sha256 "aa"
  depends_on "libbar"
end
"#,
    )
    .unwrap();
    let trust = fixture.root.join("home/.homebrew");
    std::fs::create_dir_all(&trust).unwrap();
    std::fs::write(
        trust.join("trust.json"),
        r#"{"trustedformulae":["acme/tools/widget"]}"#,
    )
    .unwrap();
    fixture.keg("libbar", "1.0", true, false, &[]);
    let text = terminal_info(&fixture, "acme/tools/widget", true);
    assert!(text.contains("Required: libbar ↑"), "{text}");
    std::fs::remove_dir_all(fixture.root.join("cache")).unwrap();
    let text = terminal_info(&fixture, "acme/tools/widget", true);
    assert!(text.contains("Required: libbar ✔"), "{text}");
    assert!(!fixture.root.join("cache/api").exists());
}

#[test]
fn info_shows_build_dependencies_of_a_tap_formula_only_for_a_source_build() {
    let fixture = Fixture::new();
    let dir = fixture
        .prefix()
        .join("Library/Taps/acme/homebrew-tools/Formula");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("widget.rb"),
        r#"class Widget < Formula
  url "https://widget.example/widget-1.0.tar.gz"
  sha256 "aa"
  depends_on "buildtool" => :build
  depends_on "libbar"
end
"#,
    )
    .unwrap();
    let trust = fixture.root.join("home/.homebrew");
    std::fs::create_dir_all(&trust).unwrap();
    std::fs::write(
        trust.join("trust.json"),
        r#"{"trustedformulae":["acme/tools/widget"]}"#,
    )
    .unwrap();
    let info = || terminal_info(&fixture, "acme/tools/widget", true);
    let text = info();
    assert!(text.contains("Build: buildtool"), "{text}");
    assert!(!text.contains("buildtool ✘"), "{text}");

    fixture.keg("libbar", "2.0", true, false, &[]);
    fixture.keg("widget", "1.0", true, true, &["libbar"]);
    set_tap(&fixture, "widget", "1.0", "acme/tools");
    let text = info();
    assert!(!text.contains("Build:"), "{text}");
    assert!(text.contains("Required: libbar ✔"), "{text}");

    let receipt = fixture
        .prefix()
        .join("Cellar/widget/1.0/INSTALL_RECEIPT.json");
    let built = std::fs::read_to_string(&receipt).unwrap().replace(
        "\"poured_from_bottle\":true",
        "\"poured_from_bottle\":false",
    );
    std::fs::write(&receipt, built).unwrap();
    let text = info();
    assert!(text.contains("Build: buildtool ✘"), "{text}");
}

#[test]
fn home_docs_and_man_point_to_ferment() {
    let fixture = Fixture::new();
    let open = |args: &[&str]| {
        let out = fixture.run_env(args, "HOMEBREW_BROWSER", "/bin/echo");
        assert!(out.status.success(), "{}", stderr(&out));
        stdout(&out)
    };
    let repo = env!("CARGO_PKG_REPOSITORY");
    for command in ["home", "homepage"] {
        assert_eq!(
            open(&[command]),
            format!("Opening ferment homepage\n{repo}\n")
        );
    }
    let docs = format!("{repo}/blob/main/README.md");
    assert_eq!(open(&["docs"]), format!("{docs}\n"));
    let man = stdout(&fixture.run(&["man"]));
    assert!(man.contains(&docs));
    assert!(man.contains("https://docs.brew.sh"));

    let packages = open(&["home", "foo", "app"]);
    assert!(packages.contains("https://foo.example\n"));
    assert!(packages.contains("https://app.example\n"));
    assert!(!packages.contains(repo));
}

#[test]
fn info_json_uses_brew_key_order_and_installed_state() {
    let fixture = Fixture::new();
    fixture.keg("foo", "1.2_1", true, true, &["libbar"]);
    let json: serde_json::Value =
        serde_json::from_slice(&fixture.run(&["info", "--json=v2", "foo"]).stdout).unwrap();
    let formula = &json["formulae"][0];
    let keys: Vec<&str> = formula
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .take(4)
        .collect();
    assert_eq!(keys, ["name", "full_name", "tap", "oldnames"]);
    assert_eq!(formula["dependencies"], serde_json::json!(["libbar"]));
    assert_eq!(
        formula["build_dependencies"],
        serde_json::json!(["buildtool"])
    );
    assert_eq!(formula["linked_keg"], "1.2_1");
    assert_eq!(formula["installed"][0]["installed_on_request"], true);
    let human = stdout(&fixture.run(&["info", "foo"]));
    assert!(
        human.starts_with(
            "==> foo: stable 1.2 (bottled) (Formula)\nFoo tool\nhttps://foo.example\nInstalled (on request)\n"
        ),
        "{human}"
    );
    assert!(human.contains("Required (1): libbar\n"), "{human}");
}

#[cfg(target_os = "macos")]
#[test]
fn zsh_shellenv_moves_only_its_own_paths_to_the_front() {
    let fixture = Fixture::new();
    let snippet = stdout(&fixture.run_env(&["shellenv", "zsh"], "FERMENT_PREFIX", "/brew[1]"));
    let run = |setup: &str| {
        let script = format!("{setup}\n{snippet}{snippet}print -rl -- \"$PATH\" \"$FPATH\"");
        let output = Command::new("/bin/zsh")
            .env_clear()
            .args(["-feuc", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        stdout(&output)
    };

    // Match the prefix literally and keep unrelated duplicates and empty entries.
    assert_eq!(
        run(
            "PATH='/custom:/brew[1]/sbin::/custom:/brew[1]/bin:/brew1/bin:'\n\
             FPATH='/my functions:/brew[1]/share/zsh/site-functions:/my functions'"
        ),
        "/brew[1]/bin:/brew[1]/sbin:/custom::/custom:/brew1/bin:\n\
         /brew[1]/share/zsh/site-functions:/my functions:/my functions\n"
    );
    assert_eq!(
        run("unset PATH FPATH"),
        "/brew[1]/bin:/brew[1]/sbin\n/brew[1]/share/zsh/site-functions\n"
    );
}

#[test]
fn paths_and_shellenv() {
    let fixture = Fixture::new();
    let prefix = fixture.prefix().display().to_string();
    assert_eq!(
        stdout(&fixture.run(&["--prefix", "foo-alias"])),
        format!("{prefix}/opt/foo\n")
    );
    let not_installed = fixture.run(&["--prefix", "--installed", "foo"]);
    assert_eq!(not_installed.status.code(), Some(1));
    assert!(stderr(&not_installed).contains("The following formulae are not installed:\nfoo"));
    let bash = stdout(&fixture.run(&["shellenv", "bash"]));
    assert!(
        bash.starts_with(&format!("export HOMEBREW_PREFIX=\"{prefix}\";\n")),
        "{bash}"
    );
    let already = fixture
        .command()
        .args(["shellenv", "bash"])
        .env("PATH", format!("{prefix}/bin:{prefix}/sbin:/usr/bin"))
        .output()
        .unwrap();
    assert!(already.stdout.is_empty());
    let cache = stdout(&fixture.run(&["--cache", "foo"]));
    assert!(
        cache.ends_with(&format!("--foo--1.2_1.{TAG}.bottle.tar.gz\n")),
        "{cache}"
    );
    assert!(Path::new(cache.trim()).starts_with(fixture.root.join("cache/downloads")));
    let version = stdout(&fixture.run(&["--version"]));
    assert!(version.starts_with("Homebrew "), "{version}");
}

#[test]
fn shellenv_does_not_duplicate_infopath() {
    let fixture = Fixture::new();
    let info = format!("{}/share/info", fixture.prefix().display());
    let snippet = stdout(&fixture.run(&["shellenv", "sh"]));
    // A login shell can reorder PATH and cause shellenv to emit the snippet again.
    let twice = |initial: Option<&str>| {
        let output = Command::new("/bin/sh")
            .env_clear()
            .envs(initial.map(|value| ("INFOPATH", value)))
            .args([
                "-euc",
                &format!("{snippet}{snippet}printf '%s' \"$INFOPATH\""),
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        stdout(&output)
    };
    assert_eq!(twice(None), format!("{info}:"));
    assert_eq!(twice(Some(&info)), info);
    let similar = format!("{info}-extra:/docs:");
    assert_eq!(twice(Some(&similar)), format!("{info}:{similar}"));
    let existing = format!("/docs:{info}:/more");
    assert_eq!(twice(Some(&existing)), existing);
}

#[test]
fn doctor_reports_the_active_prefix_and_path() {
    let fixture = Fixture::new();
    let bin = fixture.prefix().join("bin").display().to_string();
    let check = ["doctor", "check_user_path_2"];
    let ready = fixture.run_env(&check, "PATH", &bin);
    assert!(ready.status.success(), "{}", stderr(&ready));
    assert_eq!(stdout(&ready), "Your system is ready to ferment.\n");

    let missing = fixture.run(&check);
    assert_eq!(missing.status.code(), Some(1));
    assert!(stderr(&missing).contains(&format!("{bin} was not found in your PATH")));
    assert!(stderr(&missing).contains("ferment maintainers"));

    let prefix = fixture
        .root
        .join("a-longer-than-default-installation-prefix");
    let warning = fixture
        .command()
        .env("FERMENT_PREFIX", &prefix)
        .args(["doctor", "check_homebrew_prefix"])
        .output()
        .unwrap();
    assert_eq!(warning.status.code(), Some(1));
    assert!(stderr(&warning).contains(&prefix.display().to_string()));
    assert!(!stderr(&warning).contains("uninstalling Homebrew"));
    assert!(stdout(&warning).contains("Support-Tiers#tier-3"));
    assert!(stdout(&warning).contains(concat!(env!("CARGO_PKG_REPOSITORY"), "/issues")));
}

#[test]
fn help_after_a_command_changes_nothing() {
    let fixture = Fixture::new();
    fixture.keg("lonely", "0.1", true, true, &[]);
    for args in [
        &["uninstall", "lonely", "--help"][..],
        &["autoremove", "-h"],
        &["cleanup", "--help"],
    ] {
        let output = fixture.run(args);
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        let help = format!("Usage: fm {}", args[0]);
        let text = stdout(&output);
        assert!(
            text.starts_with(&help) || text.starts_with("Example usage:"),
            "{args:?}: {text}"
        );
    }
    assert!(fixture.prefix().join("Cellar/lonely/0.1").is_dir());
}

#[test]
fn autoremove_keeps_a_dependency_recorded_with_its_tap() {
    let fixture = Fixture::new();
    fixture.keg("app", "1.0", true, true, &["user/repo/lib"]);
    fixture.keg("lib", "1.0", true, false, &[]);
    fixture.keg("orphan", "1.0", true, false, &[]);
    let output = fixture.run(&["autoremove", "--dry-run"]);
    let text = stdout(&output);
    assert!(text.contains("orphan"), "{text}");
    assert!(!text.contains("lib"), "{text}");
    assert!(fixture.prefix().join("Cellar/lib/1.0").is_dir());
}

#[test]
fn uninstall_refuses_names_that_are_not_one_directory() {
    let fixture = Fixture::new();
    fixture.keg("lonely", "0.1", true, true, &[]);
    for name in ["..", ".", ""] {
        for kind in ["--cask", "--formula"] {
            let output = fixture.run(&["uninstall", kind, "--force", name]);
            assert_ne!(output.status.code(), Some(0), "{kind} {name:?}");
        }
    }
    assert!(fixture.prefix().join("Cellar/lonely/0.1").is_dir());
    assert!(fixture.prefix().join("Cellar").is_dir());
}

#[test]
fn self_update_check_reports_versions_without_installing() {
    let fixture = Fixture::new();
    let current = env!("CARGO_PKG_VERSION");
    // --force permits checks in debug builds. Never contact a real release server.
    let check = |args: &[&str]| {
        fixture
            .command()
            .env("FERMENT_RELEASES_URL", "invalid:")
            .args(["self-update", "--check", "--force"])
            .args(args)
            .output()
            .unwrap()
    };
    for (version, target, available) in [
        (current, current, false),
        ("0.0.0", "0.0.0", false),
        ("v999.0.0", "999.0.0", true),
    ] {
        let output = check(&["--version", version, "--json"]);
        let data: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("{}", stderr(&output)));
        assert_eq!(output.status.code(), Some(i32::from(available)));
        assert_eq!(
            data,
            serde_json::json!({
                "current_version": current,
                "target_version": target,
                "update_available": available,
            })
        );
    }
    let agent = check(&["--agent", "--json", "--version=999.0.0"]);
    let envelope: serde_json::Value = serde_json::from_slice(&agent.stdout).unwrap();
    assert_eq!(agent.status.code(), Some(1));
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["update_available"], true);
    assert_eq!(envelope["meta"]["exit_code"], 1);

    let plain = check(&["--version", current]);
    assert_eq!(
        stdout(&plain),
        format!("ferment {current} is up to date.\n")
    );
    let legacy = check(&["--version", current, "--agent"]);
    let envelope: serde_json::Value = serde_json::from_slice(&legacy.stdout).unwrap();
    assert_eq!(envelope["data"]["lines"][0], stdout(&plain).trim_end());

    // A failed lookup must not look like an available update.
    let failed = check(&["--json"]);
    assert!(!failed.status.success());
    assert!(stdout(&failed).is_empty());
    assert!(!failed.stderr.is_empty());
}

#[test]
fn self_update_json_requires_check() {
    let fixture = Fixture::new();
    let output = fixture.run_env(
        &["selfupdate", "--json"],
        "FERMENT_RELEASES_URL",
        "invalid:",
    );
    assert!(!output.status.success());
    assert!(stdout(&output).is_empty());
    assert!(
        stderr(&output).contains("--json requires --check"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn agent_mode_prints_one_json_line_for_success_and_failure() {
    let fixture = Fixture::new();
    fixture.keg("foo", "1.1", true, true, &["libbar"]);
    fixture.keg("libbar", "2.0", true, false, &[]);
    let envelope = |args: &[&str]| {
        let output = fixture.run(args);
        let text = stdout(&output);
        assert_eq!(text.lines().count(), 1, "{args:?}: {text}");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            value["meta"]["exit_code"].as_u64(),
            output.status.code().map(|code| code as u64),
            "{text}"
        );
        value
    };

    // A command with a JSON form gives that JSON as `data`.
    let info = envelope(&["info", "--agent", "foo"]);
    assert_eq!(info["ok"], true);
    assert_eq!(info["data"]["formulae"][0]["name"], "foo");
    let outdated = envelope(&["outdated", "--agent"]);
    assert_eq!(outdated["data"]["formulae"][0]["name"], "foo");

    // Other commands give their lines; FERMENT_AGENT works like --agent.
    let output = fixture
        .command()
        .args(["list"])
        .env("FERMENT_AGENT", "1")
        .output()
        .unwrap();
    let list: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(list["data"]["lines"], serde_json::json!(["foo", "libbar"]));

    let missing = envelope(&["install", "--agent", "nosuch"]);
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["error"]["code"], "not_found");
    assert_eq!(missing["meta"]["exit_code"], 4);
    let invalid = envelope(&["--agent", "nosuchcommand"]);
    assert_eq!(invalid["error"]["code"], "invalid");
    assert_eq!(envelope(&["tui", "--agent"])["error"]["code"], "invalid");
    assert_eq!(
        envelope(&["reset", "--agent"])["error"]["code"],
        "confirmation_required"
    );
}

#[test]
fn install_dry_run_writes_nothing_and_conflicting_flags_fail() {
    let fixture = Fixture::new();
    fixture.keg("foo", "1.2_1", true, false, &["libbar"]);
    fixture.keg("libbar", "2.0", false, false, &[]);
    let receipt = fixture
        .prefix()
        .join("Cellar/foo/1.2_1/INSTALL_RECEIPT.json");
    let before = std::fs::read(&receipt).unwrap();
    let output = fixture.run(&["install", "--dry-run", "foo"]);
    assert!(output.status.success(), "{}", stderr(&output));
    // Not marked as installed on request, and no opt link for libbar.
    assert_eq!(std::fs::read(&receipt).unwrap(), before);
    assert!(!fixture.prefix().join("opt/libbar").exists());

    for flags in [
        ["--ignore-dependencies", "--only-dependencies"],
        ["--cask", "--formula"],
    ] {
        let output = fixture.run(&["install", flags[0], flags[1], "foo"]);
        assert_eq!(output.status.code(), Some(1), "{flags:?}");
        assert!(stderr(&output).contains("mutually exclusive"), "{flags:?}");
    }
}

/// Give an installed keg's receipt another tap.
fn set_tap(fixture: &Fixture, name: &str, version: &str, tap: &str) {
    let path = fixture
        .prefix()
        .join(format!("Cellar/{name}/{version}/INSTALL_RECEIPT.json"));
    let mut receipt: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    receipt["source"]["tap"] = tap.into();
    std::fs::write(path, receipt.to_string()).unwrap();
}

#[test]
fn autoremove_removes_only_versions_installed_as_dependencies() {
    let fixture = Fixture::new();
    fixture.keg("lib", "1.0", false, false, &[]);
    fixture.keg("lib", "1.1", false, true, &[]);
    fixture.keg("lib", "1.2", false, false, &[]);
    set_tap(&fixture, "lib", "1.2", "acme/tools");
    fixture.keg("lib", "1.3", true, false, &[]);
    let output = fixture.run(&["autoremove"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let rack = fixture.prefix().join("Cellar/lib");
    for (version, kept) in [("1.0", false), ("1.1", true), ("1.2", true), ("1.3", false)] {
        assert_eq!(rack.join(version).is_dir(), kept, "{version}");
    }
}

#[test]
fn uninstall_takes_the_version_from_the_named_tap() {
    let fixture = Fixture::new();
    fixture.keg("lib", "1.0", false, true, &[]);
    set_tap(&fixture, "lib", "1.0", "acme/tools");
    fixture.keg("lib", "9.0", false, true, &[]);
    fixture.keg("lib", "10.0", true, true, &[]);
    let other = fixture.run(&["uninstall", "other/tools/lib"]);
    assert!(stderr(&other).contains("installed from another tap"));
    let output = fixture.run(&["uninstall", "acme/tools/lib"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("lib 9.0 and 10.0 are still installed."),
        "{}",
        stdout(&output)
    );
    let rack = fixture.prefix().join("Cellar/lib");
    assert!(!rack.join("1.0").exists());
    assert!(rack.join("9.0").is_dir() && rack.join("10.0").is_dir());
}

#[test]
fn pinned_packages_fail_reinstall_and_uninstall() {
    let fixture = Fixture::new();
    fixture.keg("lonely", "0.1", true, true, &[]);
    fixture.pin("lonely", "0.1");
    for command in ["reinstall", "uninstall"] {
        let output = fixture.run(&[command, "lonely"]);
        assert_eq!(output.status.code(), Some(1), "{command}");
        assert!(stderr(&output).contains("lonely is pinned. You must unpin it to"));
    }
    assert!(fixture.prefix().join("Cellar/lonely/0.1").is_dir());
}

/// `suite` needs `app` by its old token, and `app` was renamed from `old-app`.
fn renamed_cask_fixture() -> Fixture {
    let mut payload: serde_json::Value = serde_json::from_str(PAYLOAD).unwrap();
    payload["cask_renames"] = serde_json::json!({"old-app": "app"});
    payload["casks"]["suite"] = serde_json::json!({
        "version": "1.0", "url_args": ["https://suite.example/s.zip"], "sha256": "bb",
        "raw_artifacts": [[":app", ["Suite.app"]]],
        "depends_on_args": {":cask": ["old-app"], ":formula": ["lonely"]}
    });
    Fixture::with_payload(&payload.to_string())
}

#[test]
fn uninstall_checks_dependent_casks_before_it_removes_anything() {
    let fixture = renamed_cask_fixture();
    fixture.keg("lonely", "0.1", true, true, &[]);
    fixture.cask("app", "2.0");
    fixture.cask("suite", "1.0");
    let refused = fixture.run(&["uninstall", "lonely", "app"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        stderr(&refused).contains(
            "Refusing to uninstall app\nbecause it is required by suite, which is currently installed."
        ),
        "{}",
        stderr(&refused)
    );
    assert!(fixture.prefix().join("Cellar/lonely/0.1").is_dir());
    assert!(fixture.prefix().join("Caskroom/app/2.0").is_dir());

    // Both together, or on request, is fine.
    let both = fixture.run(&["uninstall", "--cask", "app", "suite"]);
    assert!(both.status.success(), "{}", stderr(&both));
    assert!(!fixture.prefix().join("Caskroom/app").exists());
}

#[test]
fn uninstall_finds_a_renamed_cask_but_not_another_taps() {
    let fixture = renamed_cask_fixture();
    fixture.cask("old-app", "1.0");
    fixture.cask("app", "7.0");
    std::fs::write(
        fixture
            .prefix()
            .join("Caskroom/app/.metadata/INSTALL_RECEIPT.json"),
        r#"{"source":{"tap":"acme/tools"},"uninstall_artifacts":[]}"#,
    )
    .unwrap();
    // The tap's `app` is not homebrew/cask's: no upgrade, and not removed.
    assert!(!stdout(&fixture.run(&["outdated", "--cask"])).contains("app\n"));
    let output = fixture.run(&["uninstall", "--cask", "homebrew/cask/app"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!fixture.prefix().join("Caskroom/old-app").exists());
    assert!(fixture.prefix().join("Caskroom/app/7.0").is_dir());
    let wrong = fixture.run(&["uninstall", "--cask", "other/tools/app"]);
    assert_eq!(wrong.status.code(), Some(1));
    let right = fixture.run(&["uninstall", "--cask", "acme/tools/app"]);
    assert!(right.status.success(), "{}", stderr(&right));
    assert!(!fixture.prefix().join("Caskroom/app").exists());
}

#[test]
fn bundle_cleanup_keeps_what_the_brewfile_needs() {
    let fixture = renamed_cask_fixture();
    for name in ["foo", "lonely", "rust", "buildtool"] {
        fixture.keg(name, "1.0", true, true, &[]);
    }
    for token in ["app", "suite", "behind"] {
        fixture.cask(token, "1.0");
    }
    let brewfile = fixture.root.join("Brewfile");
    std::fs::write(
        &brewfile,
        "brew \"foo\"\ncask \"suite\"\ncargo \"ripgrep\"\n",
    )
    .unwrap();
    let output = fixture.run(&[
        "bundle",
        "cleanup",
        &format!("--file={}", brewfile.display()),
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "==> Would uninstall formulae:\nbuildtool\n==> Would uninstall casks:\nbehind\nRun `fm bundle cleanup --force` with the same options to make these changes.\n"
    );
}

/// A gzipped tar of `foo/1.2_1/bin/foo`, the bottle of the payload's `foo`.
fn foo_bottle() -> &'static [u8] {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("foo/1.2_1/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("foo"), "#!/bin/sh\n").unwrap();
    let archive = dir.path().join("foo.tar.gz");
    let status = Command::new("tar")
        .args(["-czf".as_ref(), archive.as_os_str()])
        .arg("-C")
        .arg(dir.path())
        .arg("foo")
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::read(archive).unwrap().leak()
}

#[test]
fn upgrades_need_build_provenance_and_keep_an_unlinked_formula_unlinked() {
    let bottle = foo_bottle();
    let (url, _) = serve(bottle);
    let mut payload: serde_json::Value = serde_json::from_str(PAYLOAD).unwrap();
    payload["formulae"]["foo"]["bottle_checksum"] = ferment_core::sha256_hex(bottle).into();
    payload["formulae"]["foo"]["stable_dependencies"] = serde_json::json!([]);
    // (linked before, has its opt link, linked after)
    for (was_linked, opt, linked) in [
        (false, true, false),
        (true, true, true),
        (false, false, true),
    ] {
        let fixture = Fixture::with_payload(&payload.to_string());
        fixture.keg("foo", "1.1", true, true, &[]);
        if !opt {
            std::fs::remove_file(fixture.prefix().join("opt/foo")).unwrap();
        }
        let links = fixture.prefix().join("var/homebrew/linked/foo");
        if !was_linked {
            std::fs::remove_file(&links).unwrap();
        }
        let upgrade = |skip: &str| {
            fixture
                .command()
                .env("HOMEBREW_BOTTLE_DOMAIN", &url)
                .env("HOMEBREW_NO_VERIFY_ATTESTATIONS", skip)
                .env("HOMEBREW_NO_AUTOREMOVE", "1")
                .args(["upgrade", "foo"])
                .output()
                .unwrap()
        };
        // This bottle has no manifest, so nothing says who built it.
        let supported = cfg!(target_os = "linux")
            || (cfg!(target_arch = "aarch64")
                && ferment_core::config::Platform::detect()
                    .macos_version
                    .is_some_and(|(major, _)| major >= 15));
        if supported {
            let refused = upgrade("");
            assert_eq!(refused.status.code(), Some(1));
            assert!(
                stderr(&refused).contains("has no build provenance attestation"),
                "{}",
                stderr(&refused)
            );
            assert!(!fixture.prefix().join("Cellar/foo/1.2_1").exists());
            assert!(fixture.prefix().join("Cellar/foo/1.1").is_dir());
        }
        let upgraded = upgrade("1");
        assert!(upgraded.status.success(), "{}", stderr(&upgraded));
        assert!(fixture.prefix().join("Cellar/foo/1.2_1/bin/foo").is_file());
        assert!(fixture.prefix().join("opt/foo/bin/foo").is_file());
        assert_eq!(links.symlink_metadata().is_ok(), linked);
        assert_eq!(fixture.prefix().join("bin/foo").exists(), linked);
    }
}

#[test]
fn pin_warns_when_a_linked_sibling_runs_instead() {
    let mut payload: serde_json::Value = serde_json::from_str(PAYLOAD).unwrap();
    payload["formulae"]["tool@8"] = payload["formulae"]["lonely"].clone();
    payload["formulae"]["tool@8"]["keg_only_args"] = serde_json::json!([":versioned_formula"]);
    let fixture = Fixture::with_payload(&payload.to_string());
    fixture.keg("tool", "9.0", true, true, &[]);
    fixture.keg("tool@8", "8.0", true, true, &[]);
    let prefix = fixture.prefix();
    std::fs::remove_file(prefix.join("var/homebrew/linked/tool@8")).unwrap();
    std::fs::write(prefix.join("Cellar/tool@8/8.0/bin/tool"), "").unwrap();
    std::fs::create_dir_all(prefix.join("bin")).unwrap();
    std::os::unix::fs::symlink("../Cellar/tool/9.0/bin/tool", prefix.join("bin/tool")).unwrap();
    let path = format!("{}:/usr/bin:/bin", prefix.join("bin").display());
    let warned = fixture.run_env(&["pin", "tool@8"], "PATH", &path);
    assert_eq!(
        stderr(&warned),
        "Warning: tool@8 is pinned, but tool (9.0) is the linked version.\nTo remove the pin, run:\n  fm unpin tool@8\nOr to switch to tool@8, run:\n  fm link tool@8\n"
    );
    assert!(fixture.run(&["unpin", "tool@8"]).status.success());
    // Without the sibling's commands on PATH there is nothing to warn about.
    assert_eq!(stderr(&fixture.run(&["pin", "tool@8"])), "");
}

#[test]
fn cask_info_names_the_type_conflicts_and_tap() {
    let mut payload: serde_json::Value = serde_json::from_str(PAYLOAD).unwrap();
    payload["casks"]["app"]["conflicts_with_args"] =
        serde_json::json!({":cask": ["selfupd", "behind"]});
    let fixture = Fixture::with_payload(&payload.to_string());
    let text = stdout(&fixture.run(&["info", "app"]));
    assert!(
        text.starts_with(
            "==> app (App): 2.0 (Cask)\nAn app\nhttps://app.example\nConflicts with:\n  behind\n  selfupd\nNot installed\n"
        ),
        "{text}"
    );
    fixture.cask("behind", "3.0");
    let text = stdout(&fixture.run(&["info", "app"]));
    assert!(
        text.contains("Conflicts with installed:\n  behind\nNot installed\n"),
        "{text}"
    );
}

/// Between `fm update` and `fm upgrade` a restart runs the old version, so
/// the service must not get the new version's options.
#[cfg(target_os = "macos")]
#[test]
fn a_service_runs_as_its_installed_version_defines_it() {
    let mut payload: serde_json::Value = serde_json::from_str(PAYLOAD).unwrap();
    payload["formulae"]["foo"]["service_run_args"] =
        serde_json::json!([["$HOMEBREW_PREFIX/opt/foo/bin/foo", "--new"]]);
    let fixture = Fixture::with_payload(&payload.to_string());
    let command = || -> String {
        let output = fixture.run(&["services", "info", "foo", "--json"]);
        let json: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("{}", stderr(&output)));
        json[0]["command"].as_str().unwrap().to_owned()
    };
    fixture.keg("foo", "1.1", true, true, &[]);
    // Without the keg's own formula, the current one has to do.
    assert!(
        command().ends_with("/opt/foo/bin/foo --new"),
        "{}",
        command()
    );
    let dir = fixture.prefix().join("Cellar/foo/1.1/.brew");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("foo.rb"),
        r#"class Foo < Formula
  desc "Foo tool"
  homepage "https://foo.example"
  url "https://foo.example/foo-1.1.tar.gz"
  sha256 "aa"
  service do
    run [opt_bin/"foo", "--old"]
  end
end
"#,
    )
    .unwrap();
    assert!(
        command().ends_with("/opt/foo/bin/foo --old"),
        "{}",
        command()
    );
    fixture.keg("foo", "1.2_1", true, true, &[]);
    assert!(
        command().ends_with("/opt/foo/bin/foo --new"),
        "{}",
        command()
    );
}

#[test]
fn uninstall_and_bundle_cleanup_work_without_a_package_index() {
    let fixture = Fixture::new();
    std::fs::remove_dir_all(fixture.root.join("cache")).unwrap();
    let run = |args: &[&str]| {
        fixture
            .command()
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .args(args)
            .output()
            .unwrap()
    };
    let unknown = run(&["uninstall", "nothere"]);
    assert!(
        stderr(&unknown).contains("No such keg:"),
        "{}",
        stderr(&unknown)
    );
    for token in ["app", "suite", "behind"] {
        fixture.cask(token, "1.0");
    }
    // Offline, the receipts still tell which casks need each other.
    std::fs::write(
        fixture
            .prefix()
            .join("Caskroom/suite/.metadata/INSTALL_RECEIPT.json"),
        r#"{"source":{"tap":"homebrew/cask"},"uninstall_artifacts":[],"runtime_dependencies":{"cask":[{"full_name":"app"}]}}"#,
    )
    .unwrap();
    let refused = run(&["uninstall", "--cask", "app"]);
    assert!(
        stderr(&refused).contains("required by suite"),
        "{}",
        stderr(&refused)
    );
    let brewfile = fixture.root.join("Brewfile");
    std::fs::write(&brewfile, "cask \"suite\"\ncask \"absent\"\n").unwrap();
    let cleanup = run(&[
        "bundle",
        "cleanup",
        &format!("--file={}", brewfile.display()),
    ]);
    assert!(
        stdout(&cleanup).contains("Would uninstall casks:\nbehind\nRun"),
        "{}{}",
        stdout(&cleanup),
        stderr(&cleanup)
    );
    let removed = run(&["uninstall", "--cask", "suite"]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(!fixture.prefix().join("Caskroom/suite").exists());
}
