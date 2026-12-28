//! The superenv compiler wrapper: a port of brew's `shims/super/cc`.
//!
//! During a source build, `cc`, `clang`, `gcc`, `c++`, `ld` and friends on
//! `PATH` are links to ferment itself. Started under one of those names,
//! ferment rewrites the arguments like brew's Ruby shim (drop unsafe flags,
//! keep include and library paths of declared dependencies only, add the
//! dependency, rpath and linker flags from the `HOMEBREW_*` environment that
//! [`super::env`] sets) and executes the real compiler.

use std::collections::HashSet;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};

/// The compiler and linker names that a build's wrapper directory links to
/// ferment (brew's `shims/*/super/bin`), besides versioned `gcc-<n>`.
pub const WRAPPERS: &[&str] = &[
    "cc", "c89", "c99", "c++", "cpp", "clang", "clang++", "gcc", "g++", "ld", "ld.gold", "gold",
];

/// Names ferment answers to as a compiler wrapper.
pub fn is_wrapper_name(name: &str) -> bool {
    WRAPPERS.contains(&name)
        || ["gcc-", "g++-"].iter().any(|prefix| {
            name.strip_prefix(prefix).is_some_and(|rest| {
                !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '.')
            })
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Cpp,
    Ld,
    Cc,
    Cxx,
    CcE,
    CxxLd,
    CcLd,
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

fn path_split(key: &str) -> Vec<String> {
    env(key)
        .map(|value| {
            value
                .split(':')
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// GNU `realpath -m`: canonicalise the existing part, keep the rest.
fn canonical_path(path: &str) -> String {
    let path = Path::new(path);
    let mut existing = path;
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        if existing.exists() {
            break;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return path.to_string_lossy().into_owned(),
        }
    }
    let mut real = std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    for name in rest.into_iter().rev() {
        real.push(name);
    }
    real.to_string_lossy().into_owned()
}

struct Cmd {
    arg0: String,
    args: Vec<String>,
    positional: Vec<String>,
    config: String,
    prefix: String,
    sysroot: Option<String>,
    optflags: Vec<String>,
    deps: HashSet<String>,
    formula_buildpath: Option<String>,
    self_dir: Option<String>,
    build_dir: Option<String>,
    keg_dirs: Vec<String>,
    prefix_dirs: Vec<String>,
    lset: HashSet<String>,
    iset: HashSet<String>,
}

const MAC: bool = cfg!(target_os = "macos");

impl Cmd {
    fn new(arg0: &str, argv: Vec<String>) -> Cmd {
        let (args, positional) = match argv.iter().position(|arg| arg == "--") {
            Some(at) => (argv[..at].to_vec(), argv[at..].to_vec()),
            None => (argv, Vec::new()),
        };
        let prefix = env("HOMEBREW_PREFIX").unwrap_or_default();
        let formula_prefix = env("HOMEBREW_FORMULA_PREFIX");
        let formula_buildpath = env("HOMEBREW_FORMULA_BUILDPATH");
        let keg_dirs = [env("HOMEBREW_OPT"), env("HOMEBREW_CELLAR")]
            .into_iter()
            .flatten()
            .map(|dir| canonical_path(&dir))
            .collect();
        let prefix_dirs = [
            Some(prefix.clone()),
            env("HOMEBREW_CACHE"),
            env("HOMEBREW_TEMP"),
        ]
        .into_iter()
        .flatten()
        .filter(|dir| !dir.is_empty())
        .map(|dir| canonical_path(&dir))
        .collect();
        Cmd {
            arg0: arg0.to_owned(),
            args,
            positional,
            config: env("HOMEBREW_CCCFG").unwrap_or_default(),
            prefix,
            sysroot: env("HOMEBREW_SDKROOT"),
            optflags: env("HOMEBREW_OPTFLAGS")
                .map(|flags| flags.split_whitespace().map(str::to_owned).collect())
                .unwrap_or_default(),
            deps: env("HOMEBREW_DEPENDENCIES")
                .map(|deps| deps.split(',').map(str::to_owned).collect())
                .unwrap_or_default(),
            self_dir: formula_prefix.map(|dir| format!("{}/", canonical_path(&dir))),
            build_dir: formula_buildpath.as_deref().map(canonical_path),
            formula_buildpath,
            keg_dirs,
            prefix_dirs,
            lset: HashSet::new(),
            iset: HashSet::new(),
        }
    }

    fn is_cxx_name(&self) -> bool {
        ["c++", "g++", "clang++"]
            .iter()
            .any(|name| self.arg0.contains(name))
    }

    fn mode(&self) -> Mode {
        if self.arg0 == "cpp" {
            Mode::Cpp
        } else if matches!(self.arg0.as_str(), "ld" | "ld.gold" | "gold") {
            Mode::Ld
        } else if self.args.iter().any(|arg| arg == "-c") {
            if self.is_cxx_name() {
                Mode::Cxx
            } else {
                Mode::Cc
            }
        } else if self.args.iter().any(|arg| arg == "-xc++-header")
            || self
                .args
                .windows(2)
                .any(|pair| pair[0] == "-x" && pair[1] == "c++-header")
        {
            Mode::Cxx
        } else if self.args.iter().any(|arg| arg == "-E") {
            Mode::CcE
        } else if self.is_cxx_name() {
            Mode::CxxLd
        } else {
            Mode::CcLd
        }
    }

    /// The real tool: `HOMEBREW_CC` (`clang`, `gcc-14`, `llvm_clang`) or its
    /// C++ form for C++ names.
    fn tool(&self) -> String {
        // brew's sanity rule: an unset HOMEBREW_CC, or `cc`, means clang.
        let cc = env("HOMEBREW_CC")
            .filter(|cc| cc != "cc")
            .unwrap_or_else(|| "clang".into());
        let prefix = &self.prefix;
        match self.arg0.as_str() {
            "ld" => "ld".into(),
            "gold" | "ld.gold" => "ld.gold".into(),
            "cpp" => "cpp".into(),
            name if name.ends_with("++") || name.contains("++-") => match cc.as_str() {
                "llvm_clang" => format!("{prefix}/opt/llvm/bin/clang++"),
                "swift_clang" => format!("{prefix}/opt/swift/libexec/usr/bin/clang++"),
                other if other.contains("clang") => "clang++".into(),
                other => {
                    let version = other
                        .rsplit_once("cc")
                        .map(|(_, version)| version)
                        .filter(|version| version.starts_with('-'))
                        .unwrap_or("");
                    format!("g++{version}")
                }
            },
            _ => match cc.as_str() {
                "llvm_clang" => format!("{prefix}/opt/llvm/bin/clang"),
                "swift_clang" => format!("{prefix}/opt/swift/libexec/usr/bin/clang"),
                other => other.to_owned(),
            },
        }
    }

    fn has(&self, flag: char) -> bool {
        self.config.contains(flag)
    }

    fn configure(&self) -> bool {
        std::env::var_os("as_nl").is_some()
    }

    fn debug_symbols(&self) -> bool {
        self.has('D')
    }

    fn args(&mut self) -> Vec<String> {
        if self.args.len() == 1 && self.args[0] == "-v" {
            return self.args.clone();
        }
        let mode = self.mode();
        let mut args = if !self.has('O') || mode == Mode::Ld || self.configure() {
            self.args.clone()
        } else {
            self.refurbished_args()
        };
        if let Some(sysroot) = &self.sysroot {
            if self.tool() == "ld" {
                args.extend(["-syslibroot".into(), sysroot.clone()]);
            } else {
                args.push(format!("-isysroot{sysroot}"));
                args.push(format!("--sysroot={sysroot}"));
            }
        }
        let mut out = match mode {
            Mode::CcLd => [self.cflags(), args, self.cppflags(), self.ldflags(mode)].concat(),
            Mode::CxxLd => [self.cxxflags(), args, self.cppflags(), self.ldflags(mode)].concat(),
            Mode::Cc => [self.cflags(), args, self.cppflags()].concat(),
            Mode::Cxx => [self.cxxflags(), args, self.cppflags()].concat(),
            Mode::CcE | Mode::Cpp => [args, self.cppflags()].concat(),
            Mode::Ld => [self.ldflags(mode), args].concat(),
        };
        // A shared library binds its symbols when it loads, not on first use.
        if !MAC
            && matches!(mode, Mode::CcLd | Mode::CxxLd)
            && self.args.iter().any(|arg| arg == "-shared")
        {
            out.insert(0, "-Wl,-z,now".into());
        }
        out.extend(self.positional.iter().cloned());
        out
    }

    fn dependency_path(&self, path: &str) -> bool {
        self.keg_dirs.iter().any(|dir| {
            path.strip_prefix(dir.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
                .and_then(|rest| rest.split('/').next())
                .is_some_and(|name| self.deps.contains(name))
        })
    }

    fn keep(&self, path: &str) -> bool {
        if self
            .self_dir
            .as_deref()
            .is_some_and(|dir| path.starts_with(dir))
        {
            return true;
        }
        if self
            .keg_dirs
            .iter()
            .any(|dir| path.starts_with(dir.as_str()))
        {
            return self.dependency_path(path);
        }
        if let Some(build) = &self.build_dir
            && (path == build || path.starts_with(&format!("{build}/")))
        {
            return true;
        }
        if self
            .prefix_dirs
            .iter()
            .any(|dir| path.starts_with(dir.as_str()))
        {
            return true;
        }
        if [
            "/opt/local",
            "/opt/boxen/homebrew",
            "/opt/X11",
            "/sw",
            "/usr/X11",
        ]
        .iter()
        .any(|dir| path.starts_with(dir))
        {
            return false;
        }
        if self.prefix != "/usr/local" && path.starts_with("/usr/local") {
            return false;
        }
        MAC
    }

    fn refurbished_args(&mut self) -> Vec<String> {
        let system_library_paths: Vec<String> = {
            let mut paths = vec![format!(
                "{}/usr/lib",
                self.sysroot.clone().unwrap_or_default()
            )];
            if self.sysroot.is_none() && std::env::var_os("SDKROOT").is_none() {
                paths.push("/usr/local/lib".into());
            }
            paths
        };
        self.lset = path_split("HOMEBREW_LIBRARY_PATHS")
            .into_iter()
            .chain(system_library_paths)
            .map(|path| canonical_path(&path))
            .filter(|path| !self.dependency_path(path))
            .collect();
        self.iset = path_split("HOMEBREW_ISYSTEM_PATHS")
            .into_iter()
            .chain(path_split("HOMEBREW_INCLUDE_PATHS"))
            .map(|path| canonical_path(&path))
            .collect();
        let mut out = Vec::new();
        let args = std::mem::take(&mut self.args);
        let mut iter = args.iter().cloned();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "-arch" => {
                    let next = iter.next();
                    if self.has('K') {
                        out.push(arg);
                        out.extend(next);
                    }
                }
                "-m32" | "-m64" => {
                    if self.has('K') {
                        out.push(arg);
                    }
                }
                _ if arg.starts_with("-Xarch_") => {
                    if let Some(next) = iter.next() {
                        let refurbished = self.refurbish_arg(next, &mut iter);
                        if !refurbished.is_empty() {
                            out.push(arg);
                            out.extend(refurbished);
                        }
                    }
                }
                _ => {
                    let refurbished = self.refurbish_arg(arg, &mut iter);
                    out.extend(refurbished);
                }
            }
        }
        self.args = args;
        out
    }

    fn refurbish_arg(
        &mut self,
        arg: String,
        rest: &mut impl Iterator<Item = String>,
    ) -> Vec<String> {
        let clang = self.tool().starts_with("clang");
        let a = arg.as_str();
        let starts = |prefix: &str| a.starts_with(prefix);
        let is_debug = a == "-g"
            || (a.len() == 3 && a.starts_with("-g") && a.as_bytes()[2].is_ascii_digit())
            || starts("-gstabs")
            || starts("-ggdb");
        let is_opt = a == "-O"
            || (a.len() == 3 && a.starts_with("-O") && b"0123456789zs".contains(&a.as_bytes()[2]));
        if is_debug
            || is_opt
            || starts("-mtune=")
            || starts("-mcpu=")
            || matches!(
                a,
                "-fast"
                    | "-no-cpp-precomp"
                    | "-pedantic"
                    | "-pedantic-errors"
                    | "-Wno-long-double"
                    | "-Wno-unused-but-set-variable"
            )
        {
            return Vec::new();
        }
        if starts("-march=") {
            return if self.has('d') { vec![arg] } else { Vec::new() };
        }
        let gcc_only = matches!(
            a,
            "-fopenmp"
                | "-lgomp"
                | "-mno-fused-madd"
                | "-fforce-addr"
                | "-fno-defer-pop"
                | "-mno-dynamic-no-pic"
                | "-fearly-inlining"
                | "-fno-delete-null-pointer-checks"
                | "-fcaller-saves"
                | "-fthread-jumps"
                | "-fno-reorder-blocks"
                | "-fcse-skip-blocks"
                | "-frerun-cse-after-loop"
                | "-frerun-loop-opt"
                | "-fcse-follow-jumps"
                | "-fno-regmove"
                | "-fno-for-scope"
                | "-fno-tree-pre"
                | "-fno-tree-dominator-opts"
                | "-fuse-linker-plugin"
                | "-frounding-math"
        ) || starts("-finline-functions-called-once")
            || starts("-fno-inline-functions-called-once")
            || starts("-finline-limit")
            || starts("-fcheck-new")
            || starts("-fno-check-new");
        if gcc_only {
            return if clang { Vec::new() } else { vec![arg] };
        }
        match a {
            "-Xpreprocessor" | "-Xclang" => {
                return [Some(arg), rest.next()].into_iter().flatten().collect();
            }
            "--fast-math" => return vec![if clang { "-ffast-math".into() } else { arg }],
            "-Wno-deprecated-register" => {
                let tool = self.tool();
                return if tool.starts_with("g++-4.0") || tool.starts_with("g++-4.2") {
                    Vec::new()
                } else {
                    vec![arg]
                };
            }
            "-macosx_version_min" | "-dylib_install_name" => {
                let value = rest.next().unwrap_or_default();
                return vec![format!("-Wl,{arg},{value}")];
            }
            "-multiply_definedsuppress" => return vec!["-Wl,-multiply_defined,suppress".into()],
            "-undefineddynamic_lookup" => return vec!["-Wl,-undefined,dynamic_lookup".into()],
            "-dylib" => return vec![format!("-Wl,{arg}")],
            _ => {}
        }
        if let Some(version) = a.strip_prefix("-mmacosx-version-min=") {
            let major: u32 = version
                .split('.')
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let oldest: u32 = env("HOMEBREW_MACOS_OLDEST_ALLOWED")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            return vec![if major < oldest {
                format!("-mmacosx-version-min={oldest}")
            } else {
                arg
            }];
        }
        if starts("-Wl,-z,defs") {
            return Vec::new();
        }
        if starts("-Wa,")
            || starts("-Wl,")
            || starts("-Wp,")
            || starts("-Wno-")
            || a == "-Werror=implicit-function-declaration"
        {
            return vec![arg];
        }
        if starts("-W") {
            return Vec::new();
        }
        if let Some(sdk) = a
            .strip_prefix("-isysroot=")
            .or_else(|| a.strip_prefix("--sysroot="))
        {
            return if MAC && sdk.to_lowercase().contains("osx") {
                Vec::new()
            } else {
                vec![arg]
            };
        }
        for flag in ["-isysroot", "--sysroot"] {
            if let Some(attached) = a.strip_prefix(flag) {
                let attached = (!attached.is_empty()).then(|| attached.to_owned());
                if MAC {
                    let sdk = attached.or_else(|| rest.next()).unwrap_or_default();
                    return if !sdk.to_lowercase().contains("osx") && !sdk.is_empty() {
                        vec![format!("-isysroot{sdk}")]
                    } else {
                        Vec::new()
                    };
                }
                let mut out = vec![arg.clone()];
                if attached.is_none() {
                    out.extend(rest.next());
                }
                return out;
            }
        }
        for (flag, is_include) in [("-I", true), ("-L", false)] {
            if let Some(attached) = a.strip_prefix(flag) {
                let value = if attached.is_empty() {
                    rest.next().unwrap_or_default()
                } else {
                    attached.to_owned()
                };
                let path = canonical_path(&value);
                let kept = self.keep(&path);
                let set = if is_include {
                    &mut self.iset
                } else {
                    &mut self.lset
                };
                return if kept && set.insert(path) {
                    vec![format!("{flag}{value}")]
                } else {
                    Vec::new()
                };
            }
        }
        vec![arg]
    }

    fn cflags(&self) -> Vec<String> {
        let mut args = Vec::new();
        if !self.has('O') && !self.configure() {
            return args;
        }
        let tool = self.tool();
        if MAC
            && (tool == "clang" || tool == "clang++")
            && env("HOMEBREW_PROCESSOR").as_deref() == Some("Intel")
            && env("HOMEBREW_PHYSICAL_PROCESSOR").as_deref() == Some("arm64")
        {
            args.extend(["-arch".into(), "x86_64".into()]);
        }
        if !self.configure() {
            args.push("-w".into());
        }
        args.push(format!(
            "-{}",
            env("HOMEBREW_OPTIMIZATION_LEVEL").unwrap_or_else(|| "Os".into())
        ));
        for optflag in &self.optflags {
            let flag = optflag.split('=').next().unwrap_or("");
            if !self.has('d') || !self.args.iter().any(|arg| arg.starts_with(flag)) {
                args.push(optflag.clone());
            }
        }
        if self.arg0 == "c89" || self.arg0 == "c99" {
            args.push(format!("-std={}", self.arg0));
        }
        if self.debug_symbols() {
            args.push("-g".into());
        }
        args
    }

    fn cxxflags(&self) -> Vec<String> {
        let mut args = self.cflags();
        if self.has('x') {
            args.push("-std=c++11".into());
        }
        if self.has('g') {
            args.push("-stdlib=libc++".into());
        }
        if self.has('h') {
            args.push("-stdlib=libstdc++".into());
        }
        args
    }

    fn cppflags(&self) -> Vec<String> {
        let mut args = path_flags("-isystem", &path_split("HOMEBREW_ISYSTEM_PATHS"));
        args.extend(path_flags("-I", &path_split("HOMEBREW_INCLUDE_PATHS")));
        if self.deps.iter().any(|dep| dep.starts_with("glibc@")) {
            args.push("-nostdinc".into());
        }
        if let Some(buildpath) = &self.formula_buildpath
            && !self.debug_symbols()
        {
            args.push(format!("-ffile-prefix-map={buildpath}=."));
        }
        if self.has('b') {
            args.push("-mbranch-protection=standard".into());
        }
        args
    }

    fn ldflags(&self, mode: Mode) -> Vec<String> {
        let mut args = path_flags("-L", &path_split("HOMEBREW_LIBRARY_PATHS"));
        if MAC {
            let calls_ld = self.calls_ld(mode);
            let linker_flags: Vec<String> = self
                .args
                .iter()
                .filter_map(|arg| arg.strip_prefix("-Wl,"))
                .flat_map(|flags| flags.split(',').map(str::to_owned))
                .collect();
            let no_fixup_chains = self.has('f')
                && calls_ld
                && (self
                    .args
                    .windows(2)
                    .any(|p| p[0] == "-undefined" && p[1] == "dynamic_lookup")
                    || linker_flags
                        .windows(2)
                        .any(|p| p[0] == "-undefined" && p[1] == "dynamic_lookup")
                    || self
                        .args
                        .iter()
                        .any(|arg| arg == "-undefineddynamic_lookup"));
            let ld_classic = self.has('c')
                && calls_ld
                && (self.args.iter().any(|arg| arg == "-dead_strip_dylibs")
                    || linker_flags.iter().any(|arg| arg == "-dead_strip_dylibs"));
            let oso_prefix = !self.configure() && !self.debug_symbols();
            match mode {
                Mode::Ld => {
                    args.push("-headerpad_max_install_names".into());
                    if self.has('w') {
                        args.push("-no_weak_imports".into());
                    }
                    if no_fixup_chains {
                        args.push("-no_fixup_chains".into());
                    }
                    if oso_prefix && let Some(buildpath) = &self.formula_buildpath {
                        args.extend(["-oso_prefix".into(), buildpath.clone()]);
                    }
                    if ld_classic {
                        args.push("-ld_classic".into());
                    }
                }
                Mode::CcLd | Mode::CxxLd => {
                    args.push("-Wl,-headerpad_max_install_names".into());
                    if self.has('w') {
                        args.push("-Wl,-no_weak_imports".into());
                    }
                    if no_fixup_chains {
                        args.push("-Wl,-no_fixup_chains".into());
                    }
                    if oso_prefix && let Some(buildpath) = &self.formula_buildpath {
                        args.push(format!("-Wl,-oso_prefix,{buildpath}"));
                    }
                    if ld_classic {
                        args.push("-Wl,-ld_classic".into());
                    }
                }
                _ => {}
            }
            return args;
        }
        let opt = env("HOMEBREW_OPT").unwrap_or_default();
        let glibc = self
            .deps
            .iter()
            .find(|dep| dep.starts_with("glibc@"))
            .cloned()
            .unwrap_or_else(|| "glibc".into());
        let wl = if mode == Mode::Ld { "" } else { "-Wl," };
        if mode != Mode::Ld {
            args.push(format!("-B{opt}/{glibc}/lib"));
        }
        let mut seen = HashSet::new();
        for path in path_split("HOMEBREW_RPATH_PATHS") {
            if seen.insert(path.clone()) {
                args.push(format!("{wl}-rpath={path}"));
            }
        }
        if let Some(linker) = env("HOMEBREW_DYNAMIC_LINKER") {
            args.push(format!("{wl}--dynamic-linker={linker}"));
        }
        args.push(format!("{wl}-rpath-link={opt}/{glibc}/lib"));
        args
    }

    fn calls_ld(&self, mode: Mode) -> bool {
        match mode {
            Mode::Ld => true,
            Mode::CcLd | Mode::CxxLd => {
                match self.args.iter().rfind(|arg| arg.starts_with("-fuse-ld=")) {
                    None => true,
                    Some(flag) => {
                        let value = flag.trim().split_once('=').map_or("", |(_, v)| v);
                        value == "ld" || value.ends_with("/usr/bin/ld")
                    }
                }
            }
            _ => false,
        }
    }
}

/// `-I`/`-L` flags for the directories that exist, in order, once each.
fn path_flags(flag: &str, paths: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    paths
        .iter()
        .filter(|path| seen.insert((*path).clone()) && Path::new(path).is_dir())
        .map(|path| format!("{flag}{path}"))
        .collect()
}

/// Run as the compiler wrapper named `arg0` and never return.
pub fn main(arg0: &str, argv: Vec<String>) -> ! {
    let mut cmd = Cmd::new(arg0, argv.clone());
    let tool = cmd.tool();
    let args = cmd.args();
    if let Some(log) = env("HOMEBREW_CC_LOG_PATH") {
        let added: Vec<&String> = args.iter().filter(|arg| !argv.contains(arg)).collect();
        let removed: Vec<&String> = argv.iter().filter(|arg| !args.contains(arg)).collect();
        let mut text = format!("{arg0} called with: {}\n", argv.join(" "));
        if !removed.is_empty() {
            text.push_str(&format!("superenv removed:  {}\n", join(&removed)));
        }
        if !added.is_empty() {
            text.push_str(&format!("superenv added:    {}\n", join(&added)));
        }
        text.push_str(&format!("superenv executed: {tool} {}\n\n", args.join(" ")));
        let file = format!("{}.cc.log", log.trim_end_matches(".log"));
        if let Ok(mut out) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
        {
            use std::io::Write as _;
            let _ = out.write_all(text.as_bytes());
        }
    }
    let error = if MAC {
        let mut command = std::process::Command::new("/usr/bin/xcrun");
        command.arg(&tool).args(&args);
        restore_ld_library_path(&mut command);
        if let Some(target) = deployment_target() {
            command.env("MACOSX_DEPLOYMENT_TARGET", target);
        }
        command.exec()
    } else {
        // Our wrapper directory leaves PATH, so `tool` is the real compiler.
        let shims = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        let paths: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default();
        let prefix_bin = PathBuf::from(format!(
            "{}/bin",
            env("HOMEBREW_PREFIX").unwrap_or_default()
        ));
        let kept = std::iter::once(prefix_bin).chain(paths.into_iter().filter(|dir| {
            std::fs::canonicalize(dir).ok()
                != shims.as_ref().and_then(|s| std::fs::canonicalize(s).ok())
                && !dir.ends_with("ferment/shims/super")
        }));
        let path = std::env::join_paths(kept).unwrap_or_default();
        let mut command = std::process::Command::new(&tool);
        command.args(&args).env("PATH", path);
        restore_ld_library_path(&mut command);
        command.exec()
    };
    eprintln!("{arg0}: could not run {tool}: {error}");
    std::process::exit(127)
}

fn join(items: &[&String]) -> String {
    items
        .iter()
        .map(|item| item.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

fn deployment_target() -> Option<String> {
    let set = std::env::vars().any(|(name, value)| {
        name.ends_with("_DEPLOYMENT_TARGET")
            && name.chars().all(|c| c.is_ascii_uppercase() || c == '_')
            && !value.is_empty()
    });
    if set {
        None
    } else {
        env("HOMEBREW_MACOSX_DEPLOYMENT_TARGET")
    }
}

/// The build saved the caller's `LD_LIBRARY_PATH` in
/// `HOMEBREW_LD_LIBRARY_PATH`; the real compiler gets it back.
fn restore_ld_library_path(command: &mut std::process::Command) {
    match std::env::var_os("HOMEBREW_LD_LIBRARY_PATH") {
        Some(value) => command.env("LD_LIBRARY_PATH", value),
        None => command.env_remove("LD_LIBRARY_PATH"),
    };
}
