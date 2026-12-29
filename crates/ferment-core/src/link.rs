//! Symlink kegs into the prefix with brew's `Keg#link` rules.
//!
//! Each top-level keg directory (`bin`, `lib`, `share`, ...) is walked in
//! pre-order. A file becomes a relative symlink such as
//! `bin/wget -> ../Cellar/wget/1.25.0_2/bin/wget`. A directory is either
//! created as a real directory and descended into ("mkpath"), or symlinked as
//! a whole, depending on per-directory rules that keep shared directories
//! (`share/man/man1`, `lib/pkgconfig`, ...) real.

use crate::cellar::Keg;
use crate::config::Paths;
use anyhow::{Context as _, Result, bail};
use regex::Regex;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Strategy {
    Link,
    Mkpath,
    SkipDir,
    SkipFile,
    Info,
}

static LOCALEDIR_RX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:locale|man)/(?:[a-z]{2}|C|POSIX)(?:_[A-Z]{2})?(?:\.[a-zA-Z\-0-9]+(?:@.+)?)?")
        .expect("valid regex")
});
static INFOFILE_RX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"info/(?:[^.].*?\.info(?:\.gz)?|dir)$").expect("valid regex"));
static FRAMEWORK_RX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^/]*\.framework(/Versions)?$").expect("valid regex"));
static PYTHON_LIB_RX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^python[23]\.\d+").expect("valid regex"));
static POSTGRES_RX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^postgresql@\d+").expect("valid regex"));

const SHARE_PATHS: [&str; 32] = [
    "aclocal",
    "cps",
    "doc",
    "info",
    "java",
    "locale",
    "man",
    "man/man1",
    "man/man2",
    "man/man3",
    "man/man4",
    "man/man5",
    "man/man6",
    "man/man7",
    "man/man8",
    "man/cat1",
    "man/cat2",
    "man/cat3",
    "man/cat4",
    "man/cat5",
    "man/cat6",
    "man/cat7",
    "man/cat8",
    "applications",
    "gnome",
    "gnome/help",
    "icons",
    "mime",
    "mime/packages",
    "mime-info",
    "pixmaps",
    "postgresql",
];

/// brew's per-directory strategy. `rel` is relative to the top directory.
fn strategy(top: &str, rel: &str) -> Strategy {
    match top {
        "etc" => Strategy::Mkpath,
        "bin" | "sbin" => Strategy::SkipDir,
        "include" => {
            if POSTGRES_RX.is_match(rel) {
                Strategy::Mkpath
            } else {
                Strategy::Link
            }
        }
        "share" => {
            if INFOFILE_RX.is_match(rel) {
                Strategy::Info
            } else if rel == "locale/locale.alias"
                || (rel.starts_with("icons/") && rel.ends_with("/icon-theme.cache"))
            {
                Strategy::SkipFile
            } else if LOCALEDIR_RX.is_match(rel)
                || rel.starts_with("icons/")
                || rel.starts_with("zsh")
                || rel.starts_with("fish")
                || rel.starts_with("pwsh")
                || rel.starts_with("lua/")
                || rel.starts_with("guile/")
                || POSTGRES_RX.is_match(rel)
                || rel.starts_with("pypy")
                || rel == "sounds"
                || SHARE_PATHS.contains(&rel)
            {
                Strategy::Mkpath
            } else {
                Strategy::Link
            }
        }
        "lib" => {
            if rel == "charset.alias" {
                Strategy::SkipFile
            } else if matches!(
                rel,
                "cps" | "pkgconfig" | "cmake" | "dtrace" | "ghc" | "php"
            ) || [
                "gdk-pixbuf",
                "gio",
                "lua",
                "mecab",
                "node",
                "ocaml",
                "perl5",
                "pypy",
                "R",
                "ruby",
            ]
            .iter()
            .any(|prefix| rel.starts_with(prefix))
                || POSTGRES_RX.is_match(rel)
                || PYTHON_LIB_RX.is_match(rel)
            {
                Strategy::Mkpath
            } else {
                Strategy::Link
            }
        }
        "Frameworks" => {
            if FRAMEWORK_RX.is_match(rel) {
                Strategy::Mkpath
            } else {
                Strategy::Link
            }
        }
        _ => Strategy::Link,
    }
}

/// Top-level keg directories that `link` walks, in brew's order.
fn link_dirs() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &[
            "etc",
            "bin",
            "sbin",
            "include",
            "share",
            "lib",
            "Frameworks",
        ]
    } else {
        &["etc", "bin", "sbin", "include", "share", "lib"]
    }
}

/// Top-level keg directories that `unlink` walks.
fn unlink_dirs() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &[
            "bin",
            "etc",
            "include",
            "lib",
            "sbin",
            "share",
            "var",
            "Frameworks",
        ]
    } else {
        &["bin", "etc", "include", "lib", "sbin", "share", "var"]
    }
}

/// Lexically normalise a path: drop `.` and resolve `..` without touching
/// the filesystem.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// The target a symlink points to, made absolute against its directory.
fn resolved(link: &Path) -> Option<PathBuf> {
    let target = std::fs::read_link(link).ok()?;
    Some(normalize(&link.parent()?.join(target)))
}

/// The relative path from directory `from` to `to` (both absolute).
pub fn relative_path(from: &Path, to: &Path) -> PathBuf {
    let from: Vec<Component<'_>> = from.components().collect();
    let to_parts: Vec<Component<'_>> = to.components().collect();
    let common = from
        .iter()
        .zip(&to_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    for part in &to_parts[common..] {
        out.push(part);
    }
    out
}

/// Create `dst` as a relative symlink to `src`, creating parent directories.
fn make_relative_symlink(dst: &Path, src: &Path) -> io::Result<()> {
    let parent = dst.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(parent)?;
    std::os::unix::fs::symlink(relative_path(parent, src), dst)
}

#[derive(Debug, Default, Clone, Copy)]
pub struct LinkOptions {
    pub overwrite: bool,
    pub dry_run: bool,
}

/// What `link` did or, for a dry run, would do.
#[derive(Debug, Default)]
pub struct LinkReport {
    pub created: usize,
    /// Dry run: paths that would be linked (or, with overwrite, deleted).
    pub listed: Vec<String>,
}

struct Linker<'a> {
    paths: &'a Paths,
    keg: &'a Keg,
    options: LinkOptions,
    report: LinkReport,
}

/// Which formula's keg a prefix path belongs to, if it is a Cellar symlink.
fn owning_formula(paths: &Paths, target: &Path) -> Option<String> {
    let relative = target.strip_prefix(&paths.cellar).ok()?;
    relative
        .components()
        .next()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
}

impl Linker<'_> {
    fn link_file(&mut self, dst: &Path, src: &Path, rel_to_keg: &Path) -> Result<()> {
        let existing = std::fs::symlink_metadata(dst).ok();
        if existing
            .as_ref()
            .is_some_and(|meta| meta.file_type().is_symlink())
            && resolved(dst).as_deref() == Some(src)
        {
            return Ok(());
        }
        if self.options.dry_run {
            if self.options.overwrite {
                if existing.is_some() {
                    self.report.listed.push(match resolved(dst) {
                        Some(target)
                            if existing
                                .as_ref()
                                .is_some_and(|meta| meta.file_type().is_symlink()) =>
                        {
                            format!("{} -> {}", dst.display(), target.display())
                        }
                        _ => dst.display().to_string(),
                    });
                }
            } else {
                self.report.listed.push(dst.display().to_string());
            }
            return Ok(());
        }
        if self.options.overwrite && existing.is_some() {
            if existing.as_ref().is_some_and(|meta| meta.is_dir()) {
                std::fs::remove_dir_all(dst)
            } else {
                std::fs::remove_file(dst)
            }
            .with_context(|| format!("remove {} to overwrite it", dst.display()))?;
        }
        match make_relative_symlink(dst, src) {
            Ok(()) => {
                self.report.created += 1;
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let owner = resolved(dst).and_then(|target| owning_formula(self.paths, &target));
                let name = &self.keg.name;
                // A dangling symlink is replaced, and so is a link into another
                // version of this formula: an upgrade unlinks only the version
                // `var/homebrew/linked` names, so a link left by a version that
                // lost its record (or kept by HOMEBREW_NO_INSTALL_CLEANUP)
                // would block every later upgrade. Anything else is a conflict.
                if std::fs::metadata(dst).is_err() || owner.as_ref() == Some(name) {
                    std::fs::remove_file(dst)?;
                    make_relative_symlink(dst, src)?;
                    self.report.created += 1;
                    return Ok(());
                }
                let rel = rel_to_keg.display();
                let target = dst.display();
                let reason = match owner {
                    Some(other) if other != *name => format!(
                        "is a symlink belonging to {other}. You can unlink it:\n  fm unlink {other}"
                    ),
                    _ => format!("already exists. You may want to remove it:\n  rm '{target}'"),
                };
                bail!(
                    "Could not symlink {rel}\nTarget {target}\n{reason}\n\nTo force the link and overwrite all conflicting files:\n  fm link --overwrite {name}\n\nTo list all files that would be deleted:\n  fm link --overwrite {name} --dry-run"
                )
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => bail!(
                "Could not symlink {}\n{} is not writable. Fix the ownership with:\n  sudo chown -R $(whoami) {}",
                rel_to_keg.display(),
                dst.parent().unwrap_or(dst).display(),
                self.paths.prefix.display()
            ),
            Err(error) => Err(error).with_context(|| format!("symlink {}", dst.display())),
        }
    }

    /// If `dst` is a symlink to another keg's directory, replace it with a
    /// real directory whose children link to that keg ("explode" it). Returns
    /// true when `dst` is now a real directory to descend into.
    fn resolve_conflict(&mut self, dst: &Path) -> Result<bool> {
        let Ok(meta) = std::fs::symlink_metadata(dst) else {
            return Ok(false);
        };
        if !meta.file_type().is_symlink() {
            return Ok(false);
        }
        let Some(target) = resolved(dst) else {
            return Ok(false);
        };
        match std::fs::symlink_metadata(&target) {
            Err(_) => {
                if !self.options.dry_run {
                    std::fs::remove_file(dst)?;
                }
                Ok(false)
            }
            Ok(target_meta) if target_meta.is_dir() => {
                if owning_formula(self.paths, &target).is_none() {
                    return Ok(false);
                }
                if self.options.dry_run {
                    return Ok(true);
                }
                std::fs::remove_file(dst)?;
                std::fs::create_dir_all(dst)?;
                let entries: Vec<_> = std::fs::read_dir(&target)?.flatten().collect();
                for entry in entries {
                    let child_dst = dst.join(entry.file_name());
                    std::os::unix::fs::symlink(relative_path(dst, &entry.path()), &child_dst)
                        .with_context(|| format!("relink {}", child_dst.display()))?;
                }
                Ok(true)
            }
            Ok(_) => Ok(false),
        }
    }

    fn walk(&mut self, top: &str, dir: &Path, rel_to_top: &Path) -> Result<()> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Ok(());
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let file_name = entry.file_name();
            let src = entry.path();
            let rel = rel_to_top.join(&file_name);
            let rel_str = rel.to_string_lossy();
            let rel_to_keg = Path::new(top).join(&rel);
            let dst = self.paths.prefix.join(&rel_to_keg);
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() || kind.is_file() {
                if file_name == ".DS_Store" {
                    continue;
                }
                let resolved_src = if kind.is_symlink() {
                    resolved(&src).unwrap_or_else(|| src.clone())
                } else {
                    src.clone()
                };
                if resolved_src == dst {
                    continue;
                }
                // Split formulae point at another keg's file at the same relative path.
                if let Ok(rest) = resolved_src.strip_prefix(self.paths.opt())
                    && rest.components().skip(1).eq(rel_to_keg.components())
                {
                    continue;
                }
                let extension = src.extension().and_then(|ext| ext.to_str());
                if matches!(extension, Some("pyc" | "pyo"))
                    && src.to_string_lossy().contains("/site-packages/")
                {
                    continue;
                }
                match strategy(top, &rel_str) {
                    Strategy::SkipFile => continue,
                    Strategy::Info => {
                        if file_name == "dir" {
                            continue;
                        }
                        self.link_file(&dst, &src, &rel_to_keg)?;
                        if !self.options.dry_run {
                            install_info(&dst, &self.paths.prefix.join("share/info/dir"));
                        }
                    }
                    _ => self.link_file(&dst, &src, &rel_to_keg)?,
                }
            } else if kind.is_dir() {
                let dst_meta = std::fs::symlink_metadata(&dst).ok();
                if dst_meta.as_ref().is_some_and(|meta| meta.is_dir()) {
                    self.walk(top, &src, &rel)?;
                    continue;
                }
                if src.extension().is_some_and(|ext| ext == "app") {
                    continue;
                }
                match strategy(top, &rel_str) {
                    Strategy::SkipDir => {}
                    Strategy::Mkpath => {
                        if !self.resolve_conflict(&dst)? && !self.options.dry_run {
                            std::fs::create_dir_all(&dst)
                                .with_context(|| format!("create {}", dst.display()))?;
                        }
                        self.walk(top, &src, &rel)?;
                    }
                    _ => {
                        if self.resolve_conflict(&dst)? {
                            self.walk(top, &src, &rel)?;
                        } else {
                            self.link_file(&dst, &src, &rel_to_keg)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// Register an info page in the `dir` file, as brew does with
/// `install-info --quiet` (errors are ignored there too).
fn install_info(page: &Path, dir_file: &Path) {
    let _ = crate::info_dir::install(page, dir_file);
}

/// `opt/<name>` (and `opt/<alias>`) → `../Cellar/<name>/<version>`.
pub fn optlink(paths: &Paths, keg: &Keg, aliases: &[String]) -> Result<()> {
    let opt = paths.opt();
    std::fs::create_dir_all(&opt).with_context(|| format!("create {}", opt.display()))?;
    for name in
        std::iter::once(&keg.name).chain(aliases.iter().filter(|alias| !alias.contains('/')))
    {
        let link = opt.join(name);
        if std::fs::symlink_metadata(&link).is_ok() {
            std::fs::remove_file(&link).with_context(|| format!("replace {}", link.display()))?;
        }
        std::os::unix::fs::symlink(relative_path(&opt, &keg.path), &link)
            .with_context(|| format!("create {}", link.display()))?;
    }
    Ok(())
}

/// Link a keg into the prefix. On failure every link created so far is
/// removed again, and the error explains the conflict.
pub fn link(paths: &Paths, keg: &Keg, options: LinkOptions) -> Result<LinkReport> {
    let record = paths.linked().join(&keg.name);
    if !options.dry_run && resolved(&record).as_deref() == Some(keg.path.as_path()) {
        crate::ui::warn("This keg was marked linked already, continuing anyway");
        std::fs::remove_file(&record).with_context(|| format!("remove {}", record.display()))?;
    }
    if std::fs::metadata(&record).is_ok_and(|meta| meta.is_dir()) {
        bail!(
            "Cannot link {}\nAnother version is already linked: {}\nRun `fm unlink {}` first",
            keg.name,
            std::fs::canonicalize(&record)
                .unwrap_or(record.clone())
                .display(),
            keg.name
        );
    }
    let mut linker = Linker {
        paths,
        keg,
        options,
        report: LinkReport::default(),
    };
    let result = (|| -> Result<()> {
        for top in link_dirs() {
            let root = keg.path.join(top);
            if root.is_dir() {
                linker.walk(top, &root, Path::new(""))?;
            }
        }
        Ok(())
    })();
    // The record is part of the link: without it the next upgrade would not
    // unlink this keg first, so a failure to write it also rolls back.
    let result = result.and_then(|()| {
        if options.dry_run {
            return Ok(());
        }
        let linked = paths.linked();
        std::fs::create_dir_all(&linked).with_context(|| format!("create {}", linked.display()))?;
        let _ = std::fs::remove_file(&record);
        std::os::unix::fs::symlink(relative_path(&linked, &keg.path), &record)
            .with_context(|| format!("create {}", record.display()))
    });
    if let Err(error) = result {
        if !options.dry_run {
            let _ = unlink(paths, keg, false);
        }
        return Err(error);
    }
    Ok(linker.report)
}

/// Directories that must stay even when empty.
fn must_exist(paths: &Paths, dir: &Path) -> bool {
    let prefix = &paths.prefix;
    [
        "bin",
        "etc",
        "include",
        "lib",
        "opt",
        "sbin",
        "share",
        "var/homebrew/linked",
        "Frameworks",
    ]
    .iter()
    .any(|keep| dir == prefix.join(keep))
}

/// Remove every prefix symlink that points into `keg`. Returns the count.
pub fn unlink(paths: &Paths, keg: &Keg, dry_run: bool) -> Result<usize> {
    let mut removed = 0;
    let mut real_dirs = Vec::new();
    let mut stack: Vec<PathBuf> = unlink_dirs()
        .iter()
        .map(|top| keg.path.join(top))
        .filter(|dir| dir.is_dir())
        .collect();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let src = entry.path();
            let Ok(rel) = src.strip_prefix(&keg.path) else {
                continue;
            };
            let dst = paths.prefix.join(rel);
            let Ok(meta) = std::fs::symlink_metadata(&dst) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                if resolved(&dst).as_deref() == Some(src.as_path()) {
                    if dry_run {
                        crate::ui::say(format_args!("{}", dst.display()));
                    } else {
                        // brew's `uninstall_info` (`install-info --delete`).
                        if INFOFILE_RX.is_match(&rel.to_string_lossy())
                            && dst.file_name().is_some_and(|name| name != "dir")
                        {
                            let _ = crate::info_dir::uninstall(&dst, &dst.with_file_name("dir"));
                        }
                        std::fs::remove_file(&dst)
                            .with_context(|| format!("remove {}", dst.display()))?;
                    }
                    removed += 1;
                }
            } else if meta.is_dir() && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                real_dirs.push(dst);
                stack.push(src);
            }
        }
    }
    if !dry_run {
        // Deepest first, so parents empty out after their children.
        real_dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
        for dir in real_dirs {
            if must_exist(paths, &dir) {
                continue;
            }
            let _ = std::fs::remove_file(dir.join(".DS_Store"));
            let _ = std::fs::remove_dir(&dir);
        }
        let record = paths.linked().join(&keg.name);
        if resolved(&record).as_deref() == Some(keg.path.as_path()) {
            std::fs::remove_file(&record)
                .with_context(|| format!("remove {}", record.display()))?;
        }
    }
    Ok(removed)
}

/// `var/homebrew/pinned/<name>` → the keg.
pub fn pin(paths: &Paths, keg: &Keg) -> Result<()> {
    let pinned = paths.pinned();
    std::fs::create_dir_all(&pinned).with_context(|| format!("create {}", pinned.display()))?;
    let link = pinned.join(&keg.name);
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(relative_path(&pinned, &keg.path), &link)
        .with_context(|| format!("create {}", link.display()))
}

pub fn unpin(paths: &Paths, name: &str) -> Result<()> {
    let pinned = paths.pinned();
    let link = pinned.join(name);
    if std::fs::symlink_metadata(&link).is_ok() {
        std::fs::remove_file(&link).with_context(|| format!("remove {}", link.display()))?;
    }
    let _ = std::fs::remove_dir(&pinned);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_paths(root: &Path) -> Paths {
        let platform = crate::config::Platform::detect();
        let mut paths = Paths::from_env(&platform);
        paths.prefix = root.to_path_buf();
        paths.cellar = root.join("Cellar");
        paths
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
    }

    #[test]
    fn strategies_match_brew() {
        assert_eq!(strategy("share", "man/man1"), Strategy::Mkpath);
        assert_eq!(strategy("share", "locale/de/LC_MESSAGES"), Strategy::Mkpath);
        assert_eq!(strategy("share", "info/wget.info"), Strategy::Info);
        assert_eq!(strategy("share", "wget"), Strategy::Link);
        assert_eq!(strategy("lib", "pkgconfig"), Strategy::Mkpath);
        assert_eq!(strategy("lib", "python3.13"), Strategy::Mkpath);
        assert_eq!(strategy("lib", "libfoo.dylib"), Strategy::Link);
        assert_eq!(strategy("bin", "sub"), Strategy::SkipDir);
    }

    #[test]
    fn link_and_unlink_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let keg = Keg::new(&paths, "foo", "1.0");
        touch(&keg.path.join("bin/foo"));
        touch(&keg.path.join("share/man/man1/foo.1"));
        touch(&keg.path.join("share/foo/data.txt"));
        touch(&keg.path.join("lib/pkgconfig/foo.pc"));
        touch(&keg.path.join("lib/libfoo.dylib"));
        touch(&keg.path.join("libexec/private"));
        optlink(&paths, &keg, &[]).unwrap();
        let report = link(&paths, &keg, LinkOptions::default()).unwrap();
        // bin/foo, man1/foo.1, share/foo (whole dir), pkgconfig/foo.pc, libfoo.dylib
        assert_eq!(report.created, 5);
        assert_eq!(
            std::fs::read_link(dir.path().join("bin/foo")).unwrap(),
            Path::new("../Cellar/foo/1.0/bin/foo")
        );
        assert_eq!(
            std::fs::read_link(dir.path().join("share/man/man1/foo.1")).unwrap(),
            Path::new("../../../Cellar/foo/1.0/share/man/man1/foo.1")
        );
        assert!(
            std::fs::symlink_metadata(dir.path().join("share/foo"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!dir.path().join("libexec").exists());
        assert_eq!(
            std::fs::read_link(paths.opt().join("foo")).unwrap(),
            Path::new("../Cellar/foo/1.0")
        );
        assert_eq!(
            std::fs::read_link(paths.linked().join("foo")).unwrap(),
            Path::new("../../../Cellar/foo/1.0")
        );
        assert_eq!(unlink(&paths, &keg, false).unwrap(), 5);
        assert!(!dir.path().join("bin/foo").exists());
        assert!(!dir.path().join("share/man").exists());
        assert!(!paths.linked().join("foo").exists());
    }

    #[test]
    fn conflicts_roll_back_and_overwrite_wins() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let keg = Keg::new(&paths, "foo", "1.0");
        touch(&keg.path.join("bin/a"));
        touch(&keg.path.join("bin/b"));
        touch(&dir.path().join("bin/b"));
        let error = link(&paths, &keg, LinkOptions::default())
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("Could not symlink bin/b"), "{error}");
        assert!(
            !dir.path().join("bin/a").exists(),
            "partial links are rolled back"
        );
        let report = link(
            &paths,
            &keg,
            LinkOptions {
                overwrite: true,
                dry_run: false,
            },
        )
        .unwrap();
        assert_eq!(report.created, 2);
    }

    /// An upgrade unlinks only the version the linked record names; a link
    /// that another version left without a record must not block the new one.
    #[test]
    fn links_of_another_version_are_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let old = Keg::new(&paths, "node", "26.15.0");
        let new = Keg::new(&paths, "node", "26.15.1");
        let other = Keg::new(&paths, "node@24", "24.1.0");
        touch(&old.path.join("bin/node"));
        touch(&new.path.join("bin/node"));
        touch(&other.path.join("bin/corepack"));
        touch(&new.path.join("bin/corepack"));
        link(&paths, &old, LinkOptions::default()).unwrap();
        link(&paths, &other, LinkOptions::default()).unwrap();
        std::fs::remove_file(paths.linked().join("node")).unwrap();
        let error = link(&paths, &new, LinkOptions::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("belonging to node@24"), "{error}");
        std::fs::remove_file(dir.path().join("bin/corepack")).unwrap();
        link(&paths, &new, LinkOptions::default()).unwrap();
        assert_eq!(
            std::fs::read_link(dir.path().join("bin/node")).unwrap(),
            Path::new("../Cellar/node/26.15.1/bin/node")
        );
    }

    #[test]
    fn shared_directory_symlinks_are_exploded() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let first = Keg::new(&paths, "one", "1");
        let second = Keg::new(&paths, "two", "1");
        touch(&first.path.join("share/common/a"));
        touch(&second.path.join("share/common/b"));
        link(&paths, &first, LinkOptions::default()).unwrap();
        link(&paths, &second, LinkOptions::default()).unwrap();
        let common = dir.path().join("share/common");
        assert!(
            !std::fs::symlink_metadata(&common)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(common.join("a").exists() && common.join("b").exists());
    }
}
