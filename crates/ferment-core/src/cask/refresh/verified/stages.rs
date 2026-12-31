//! Only the metadata of installer casks participates in the exchange.
//! Never rename, copy or purge a previously staged installer.
use super::{NO_LINKS, Plan, advances, identity};
use anyhow::{Context as _, Result, ensure};
use rustix::fs::{AtFlags, CWD, RenameFlags, renameat_with, unlinkat};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

type Entries = BTreeMap<String, (u64, u64)>;

pub(super) struct Stages<'a> {
    root: &'a Path,
    parent: File,
    active: &'a str,
    target: &'a str,
    expected: Entries,
    created: Option<File>,
}

fn open_dir(path: &Path) -> Result<File> {
    Ok(File::options()
        .read(true)
        .custom_flags(NO_LINKS | libc::O_DIRECTORY)
        .open(path)?)
}

impl<'a> Stages<'a> {
    pub(super) fn inspect(root: &'a Path, plan: &'a Plan, current: bool) -> Result<Self> {
        let mut stages = Self {
            root,
            parent: open_dir(root)?,
            active: if current { &plan.version } else { &plan.from },
            target: &plan.version,
            expected: Entries::new(),
            created: None,
        };
        stages.expected = stages.snapshot()?;
        Ok(stages)
    }

    fn bound(&self) -> Result<bool> {
        let parent = self.parent.metadata()?;
        Ok(identity(self.root)? == (parent.dev(), parent.ino())
            && self.root.canonicalize()? == self.root)
    }

    fn snapshot(&self) -> Result<Entries> {
        ensure!(self.bound()?, "installer record moved");
        let mut entries = Entries::new();
        for child in fs::read_dir(self.root)? {
            let child = child?;
            let name = child
                .file_name()
                .into_string()
                .ok()
                .context("invalid stage name")?;
            ensure!(child.file_type()?.is_dir(), "unexpected installer entry");
            if name == ".metadata" {
                continue;
            }
            // An already-current installation may have a real payload.
            if name == self.target && self.target != self.active {
                ensure!(
                    fs::read_dir(child.path())?.next().is_none(),
                    "occupied installer stage"
                );
            } else {
                ensure!(
                    name == self.active || advances(&name, self.active),
                    "unexpected staged version"
                );
            }
            entries.insert(name, identity(&child.path())?);
        }
        ensure!(
            entries.contains_key(self.active),
            "missing active installer stage"
        );
        Ok(entries)
    }

    pub(super) fn check(&self) -> Result<()> {
        ensure!(
            self.snapshot()? == self.expected,
            "installer stages changed"
        );
        Ok(())
    }

    pub(super) fn prepare(&mut self, scratch: &Path) -> Result<()> {
        self.check()?;
        if !self.expected.contains_key(self.target) {
            // Bind the new empty directory before exposing it. Never replace a
            // competing writer's stage, even if that one is empty as well.
            let path = scratch.join("stage");
            fs::create_dir(&path)?;
            let dir = open_dir(&path)?;
            let m = dir.metadata()?;
            renameat_with(
                CWD,
                &path,
                &self.parent,
                self.target,
                RenameFlags::NOREPLACE,
            )?;
            self.expected.insert(self.target.into(), (m.dev(), m.ino()));
            self.created = Some(dir);
        }
        self.check()
    }

    pub(super) fn undo(&self) -> Result<()> {
        // rmdir can only remove an empty directory. Leave a replaced or
        // populated stage alone, even when the metadata has been restored.
        if let Some(dir) = &self.created {
            let m = dir.metadata()?;
            if self.bound()?
                && identity(&self.root.join(self.target)).ok() == Some((m.dev(), m.ino()))
            {
                use rustix::io::Errno;
                match unlinkat(&self.parent, self.target, AtFlags::REMOVEDIR) {
                    Ok(()) | Err(Errno::NOTEMPTY | Errno::NOENT | Errno::EXIST) => (),
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(())
    }
}
