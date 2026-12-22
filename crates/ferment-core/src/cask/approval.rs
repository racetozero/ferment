//! Carry the user's launch approval across an upgrade of the same signed
//! app, as brew 7's `Cask::Upgrade` does. Any uncertainty leaves the new
//! download's quarantine unchanged, so macOS asks again.

use super::{artifacts::Env, fetch::QUARANTINE, record::Artifact};
use anyhow::{Context as _, bail};
use std::fs::File;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use xattr::FileExt as _;

const USER_APPROVED: u16 = 0x0040;

fn bundle(path: &Path) -> Option<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .ok()
}

/// The quarantine flags and the rest of the value: `Some(None)` when the
/// bundle has no quarantine attribute, `None` when it cannot be read.
fn quarantine(file: &File) -> Option<Option<(u16, String)>> {
    match file.get_xattr(QUARANTINE).ok()? {
        None => Some(None),
        Some(value) => parse_quarantine(&String::from_utf8(value).ok()?).map(Some),
    }
}

/// `flags;timestamp;agent;uuid`. Only the four hex flags are interpreted, as
/// brew's `user_approved?`; brew and browsers leave other fields empty.
fn parse_quarantine(value: &str) -> Option<(u16, String)> {
    let (flags, rest) = value.split_once(';')?;
    if flags.len() != 4 || !flags.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((u16::from_str_radix(flags, 16).ok()?, rest.to_owned()))
}

/// Whether the app launches without a Gatekeeper prompt: the user approved
/// it, or it is not quarantined (for example after its own updater replaced
/// it). brew carries both states forward.
fn launches_unprompted(file: &File) -> Option<bool> {
    Some(quarantine(file)?.is_none_or(|(flags, _)| flags & USER_APPROVED != 0))
}

// Verify the seal and require Developer ID distribution. Compare the signed
// identifier, team and designated requirement, never a display name. This
// is stricter than brew, which checks only the designated requirement.
#[derive(Clone, PartialEq, Eq)]
struct Identity {
    identifier: String,
    team: String,
    requirement: String,
}

fn parse_identity(description: &str, requirements: &str) -> Option<Identity> {
    let field = |key: &str| {
        let mut matches = description
            .lines()
            .filter_map(|line| line.strip_prefix(key));
        let value = matches.next()?;
        (!value.is_empty() && matches.next().is_none()).then_some(value)
    };
    let identifier = field("Identifier=")?;
    let team = field("TeamIdentifier=")?;
    let requirement = requirements.trim().strip_prefix("designated => ")?;
    if !identifier
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
        || team.len() != 10
        || !team.bytes().all(|b| b.is_ascii_alphanumeric())
        || requirement.is_empty()
        || requirement.lines().count() != 1
    {
        return None;
    }
    Some(Identity {
        identifier: identifier.to_owned(),
        team: team.to_owned(),
        requirement: requirement.to_owned(),
    })
}

fn identity(path: &Path, file: &File) -> Option<Identity> {
    let details = Command::new("/usr/bin/codesign")
        .args(["--display", "--verbose=2", "-r-"])
        .arg(path)
        .output()
        .ok()?;
    if !details.status.success() {
        return None;
    }
    let signer = parse_identity(
        std::str::from_utf8(&details.stderr).ok()?,
        std::str::from_utf8(&details.stdout).ok()?,
    )?;
    let policy = format!(
        r#"-R=anchor apple generic and identifier "{}" and certificate leaf[subject.OU] = "{}" and certificate leaf[field.1.2.840.113635.100.6.1.13] exists"#,
        signer.identifier, signer.team
    );
    // `--strict=symlinks`, not `--strict`: full strict mode also rejects
    // Finder info and resource forks, which macOS accepts and which apps
    // such as Google Chrome carry, so their approval would never carry over.
    let checked = Command::new("/usr/bin/codesign")
        .args([
            "--verify",
            "--deep",
            "--strict=symlinks",
            "--all-architectures",
            &policy,
        ])
        .arg(path)
        .output()
        .ok()?;
    // codesign operates on a path. Reject a bundle replaced during the check.
    let opened = file.metadata().ok()?;
    let current = path.symlink_metadata().ok()?;
    if !checked.status.success() || opened.dev() != current.dev() || opened.ino() != current.ino() {
        return None;
    }
    Some(signer)
}

/// The old version's apps and their signers (`None`: not verified).
pub(super) struct Approvals(Vec<(PathBuf, Option<Identity>)>);

impl Approvals {
    /// Record the old apps before they are removed, when every one of them
    /// launches without a prompt.
    pub(super) fn capture(env: &Env<'_>, artifacts: &[Artifact]) -> Option<Self> {
        let mut entries = Vec::new();
        for artifact in artifacts.iter().filter(|a| a.key == "app") {
            let path = env.moved_target(artifact).ok()?;
            let file = bundle(&path)?;
            if !launches_unprompted(&file)? {
                return None;
            }
            let signer = identity(&path, &file);
            entries.push((path, signer));
        }
        (!entries.is_empty()).then_some(Self(entries))
    }

    pub(super) fn inherit(self, token: &str, apps: &[PathBuf]) {
        if let Err(error) = self.apply(token, apps, identity) {
            crate::ui::warn(&format!("{error:#}"));
        }
    }

    fn apply(
        self,
        token: &str,
        apps: &[PathBuf],
        verify: impl Fn(&Path, &File) -> Option<Identity>,
    ) -> anyhow::Result<()> {
        // brew skips a cask whose apps changed between the versions.
        if apps.len() != self.0.len() || self.0.iter().zip(apps).any(|((old, _), app)| old != app) {
            return Ok(());
        }
        let prompt = "so macOS may prompt at its next launch; approve it in that prompt";
        // Check every app before changing any metadata. Hold the directory
        // descriptors so a later rename cannot redirect a write.
        let mut updates = Vec::new();
        for ((_, signer), app) in self.0.into_iter().zip(apps) {
            super::guard(app)?;
            let unreadable = || {
                format!(
                    "fm couldn't read the quarantine of {} to inherit {token}'s approval, {prompt}",
                    app.display()
                )
            };
            let file = bundle(app).with_context(unreadable)?;
            // An app the download did not quarantine needs no approval.
            let Some(state) = quarantine(&file).with_context(unreadable)? else {
                continue;
            };
            match (signer, verify(app, &file)) {
                (Some(old), Some(new)) if old == new => {}
                (Some(_), Some(_)) => bail!("{token}'s signer changed {prompt}"),
                _ => bail!("fm couldn't verify {token}'s signer {prompt}"),
            }
            if state.0 & USER_APPROVED == 0 {
                updates.push((app, file, state));
            }
        }
        for (app, file, state) in updates {
            let failed = || {
                format!(
                    "fm couldn't inherit {token}'s quarantine approval for {}, {prompt}",
                    app.display()
                )
            };
            // Do not overwrite a change made while codesign was running.
            if quarantine(&file).flatten().as_ref() != Some(&state) {
                bail!("{}: its quarantine changed during the check", failed());
            }
            let value = format!("{:04x};{}", state.0 | USER_APPROVED, state.1);
            file.set_xattr(QUARANTINE, value.as_bytes())
                .with_context(failed)?;
            // As brew: every file in the bundle, since helpers can run from
            // copies outside it. Symlinks are neither followed nor marked.
            let mut dirs = vec![app.clone()];
            while let Some(dir) = dirs.pop() {
                for entry in std::fs::read_dir(&dir).with_context(failed)? {
                    let entry = entry.with_context(failed)?;
                    let kind = entry.file_type().with_context(failed)?;
                    if kind.is_symlink() {
                        continue;
                    }
                    xattr::set(entry.path(), QUARANTINE, value.as_bytes()).with_context(failed)?;
                    if kind.is_dir() {
                        dirs.push(entry.path());
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_unambiguous_codesign_output() {
        let valid = "Identifier=org.example.App\nTeamIdentifier=ABCDE12345\n";
        let requirement = "designated => anchor apple generic\n";
        let signer = parse_identity(valid, requirement).unwrap();
        assert_eq!(signer.identifier, "org.example.App");
        assert_eq!(signer.team, "ABCDE12345");
        assert_eq!(signer.requirement, "anchor apple generic");
        for description in [
            "Identifier=org.example.App",
            "TeamIdentifier=ABCDE12345",
            "Identifier=invalid\"id\nTeamIdentifier=ABCDE12345",
            "Identifier=org.example.App\nTeamIdentifier=not set",
            &format!("{valid}Identifier=other"),
            &format!("{valid}TeamIdentifier=ABCDE12345"),
        ] {
            assert!(parse_identity(description, requirement).is_none());
        }
        for text in ["", "designated => ", "designated => one\ndesignated => two"] {
            assert!(parse_identity(valid, text).is_none());
        }
    }

    #[test]
    fn quarantine_flags_are_four_hex_digits() {
        for value in ["", "0040", "+040;00;Agent;id", "40;00;Agent;id"] {
            assert!(parse_quarantine(value).is_none(), "{value}");
        }
        // brew leaves the agent empty (`01c1;6b204075;;D7F5…`).
        assert_eq!(
            parse_quarantine("0081;6b204075;;D7F5DEBF").unwrap(),
            (0x0081, "6b204075;;D7F5DEBF".to_owned())
        );
        let value = super::super::fetch::quarantine_value("01c1");
        assert_eq!(parse_quarantine(&value).unwrap().0, 0x01c1);
    }

    #[cfg(target_os = "macos")]
    mod bundles {
        use super::*;

        const NEW: &[u8] = b"0181;abcdef00;;new";

        fn signer() -> Identity {
            Identity {
                identifier: "org.example.App".into(),
                team: "ABCDE12345".into(),
                requirement: "example requirement".into(),
            }
        }

        fn app(dir: &Path, name: &str) -> PathBuf {
            let app = dir.join(name);
            std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
            std::fs::write(app.join("Contents/MacOS/Example"), b"x").unwrap();
            xattr::set(&app, QUARANTINE, NEW).unwrap();
            app
        }

        #[test]
        fn approved_or_unquarantined_apps_launch_unprompted() {
            let dir = tempfile::tempdir().unwrap();
            let app = dir.path().join("Example.app");
            std::fs::create_dir(&app).unwrap();
            let unprompted = || launches_unprompted(&bundle(&app).unwrap());
            assert_eq!(unprompted(), Some(true));
            xattr::set(&app, QUARANTINE, NEW).unwrap();
            assert_eq!(unprompted(), Some(false));
            xattr::set(&app, QUARANTINE, b"00c1;12345678;;old").unwrap();
            assert_eq!(unprompted(), Some(true));
            xattr::set(&app, QUARANTINE, b"garbage").unwrap();
            assert_eq!(unprompted(), None);
        }

        #[test]
        fn approval_marks_the_whole_bundle_of_the_same_signer() {
            let dir = tempfile::tempdir().unwrap();
            let app = app(dir.path(), "Example.app");
            let outside = dir.path().join("outside");
            std::fs::write(&outside, b"x").unwrap();
            std::os::unix::fs::symlink(&outside, app.join("Contents/link")).unwrap();
            Approvals(vec![(app.clone(), Some(signer()))])
                .apply("example", std::slice::from_ref(&app), |_, _| Some(signer()))
                .unwrap();
            for path in [app.clone(), app.join("Contents/MacOS/Example")] {
                assert_eq!(
                    xattr::get(&path, QUARANTINE).unwrap().unwrap(),
                    b"01c1;abcdef00;;new"
                );
            }
            assert!(xattr::get(&outside, QUARANTINE).unwrap().is_none());
        }

        #[test]
        fn preserve_changes_during_verification() {
            let dir = tempfile::tempdir().unwrap();
            let app = app(dir.path(), "Example.app");
            let previous = Approvals(vec![(app.clone(), Some(signer()))]);
            let changed = b"0181;abcdef01;;changed";
            let result = previous.apply("example", std::slice::from_ref(&app), |_, file| {
                file.set_xattr(QUARANTINE, changed).unwrap();
                Some(signer())
            });
            assert!(result.is_err());
            assert_eq!(xattr::get(&app, QUARANTINE).unwrap().unwrap(), changed);
        }

        #[test]
        fn verify_every_target_before_inheriting_approval() {
            let dir = tempfile::tempdir().unwrap();
            let apps = [app(dir.path(), "First.app"), app(dir.path(), "Second.app")];
            let previous = |old: Option<Identity>| {
                Approvals(
                    apps.iter()
                        .map(|path| (path.clone(), old.clone()))
                        .collect(),
                )
            };
            // Changed apps are skipped, as brew does.
            previous(Some(signer()))
                .apply("example", &apps[..1], |_, _| panic!())
                .unwrap();
            previous(Some(signer()))
                .apply(
                    "example",
                    &[apps[1].clone(), apps[0].clone()],
                    |_, _| panic!(),
                )
                .unwrap();
            let error = previous(None)
                .apply("example", &apps, |_, _| Some(signer()))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("couldn't verify example's signer"),
                "{error}"
            );
            for (replacement, message) in [
                (None, "couldn't verify"),
                (
                    Some(Identity {
                        identifier: "org.example.Other".into(),
                        ..signer()
                    }),
                    "signer changed",
                ),
                (
                    Some(Identity {
                        team: "OTHER12345".into(),
                        ..signer()
                    }),
                    "signer changed",
                ),
                (
                    Some(Identity {
                        requirement: "other requirement".into(),
                        ..signer()
                    }),
                    "signer changed",
                ),
            ] {
                let error = previous(Some(signer()))
                    .apply("example", &apps, |path, _| {
                        if path == apps[0] {
                            Some(signer())
                        } else {
                            replacement.clone()
                        }
                    })
                    .unwrap_err()
                    .to_string();
                assert!(error.contains(message), "{error}");
                for app in &apps {
                    assert_eq!(xattr::get(app, QUARANTINE).unwrap().unwrap(), NEW);
                }
            }
            std::fs::remove_dir_all(&apps[1]).unwrap();
            std::os::unix::fs::symlink(&apps[0], &apps[1]).unwrap();
            assert!(
                previous(Some(signer()))
                    .apply("example", &apps, |_, _| Some(signer()))
                    .is_err()
            );
            assert_eq!(xattr::get(&apps[0], QUARANTINE).unwrap().unwrap(), NEW);
        }
    }
}
