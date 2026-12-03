use std::env::consts;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::build::CApiConfig;
use anyhow::*;
use cargo::compiler::CompileTarget;
use cargo_platform::Cfg;

/// Split a target string to its components
///
/// Because of https://github.com/rust-lang/rust/issues/61558
/// It uses internally `rustc` to validate the string.
#[derive(Clone, Debug)]
pub struct Target {
    pub is_target_overridden: bool,
    pub arch: String,
    // pub vendor: String,
    pub os: String,
    pub env: String,
    pub target: Option<CompileTarget>,
    pub cfg: Vec<Cfg>,
}

/// Platform family shared by naming, install layout, linker args and warnings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TargetFamily {
    Elf,
    Apple,
    Windows,
    Cygwin,
}

impl TargetFamily {
    pub(crate) fn from_os(os: &str) -> Option<Self> {
        match os {
            "none" | "linux" | "freebsd" | "dragonfly" | "netbsd" | "android" | "haiku"
            | "illumos" | "openbsd" | "emscripten" | "hurd" => Some(Self::Elf),
            "macos" | "ios" | "tvos" | "visionos" => Some(Self::Apple),
            "windows" => Some(Self::Windows),
            "cygwin" => Some(Self::Cygwin),
            _ => None,
        }
    }
}

impl Target {
    pub(crate) fn family(&self) -> Option<TargetFamily> {
        TargetFamily::from_os(&self.os)
    }

    pub fn new<T: AsRef<std::ffi::OsStr> + AsRef<str>>(
        target: Option<T>,
        is_target_overridden: bool,
    ) -> Result<Self> {
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let mut cmd = std::process::Command::new(rustc);
        let target = target.as_ref();

        cmd.arg("--print").arg("cfg");
        if let Some(target) = target {
            cmd.arg("--target").arg(target);
        }

        let out = cmd.output()?;
        if out.status.success() {
            fn match_re(re: regex::Regex, s: &str) -> String {
                re.captures(s)
                    .map_or("", |cap| cap.get(1).unwrap().as_str())
                    .to_owned()
            }

            let arch_re = regex::Regex::new(r#"target_arch="(.+)""#).unwrap();
            // let vendor_re = regex::Regex::new(r#"target_vendor="(.+)""#).unwrap();
            let os_re = regex::Regex::new(r#"target_os="(.+)""#).unwrap();
            let env_re = regex::Regex::new(r#"target_env="(.+)""#).unwrap();

            let s = std::str::from_utf8(&out.stdout).unwrap();

            let lines = s.lines();

            let cfg = lines
                .map(|line| Ok(Cfg::from_str(line)?))
                .collect::<Result<Vec<_>>>()
                .with_context(|| {
                    format!(
                        "failed to parse the cfg from `rustc --print=cfg`, got:\n{}",
                        s
                    )
                })?;

            Ok(Target {
                arch: match_re(arch_re, s),
                // vendor: match_re(vendor_re, s),
                os: match_re(os_re, s),
                env: match_re(env_re, s),
                is_target_overridden,
                target: target
                    .map(|t| CompileTarget::new(t.as_ref(), false))
                    .transpose()?,
                cfg,
            })
        } else {
            Err(anyhow!("Cannot run {:?}", cmd))
        }
    }

    /// Produce the target name, if known
    pub fn name(&self) -> Option<&str> {
        self.target.as_ref().map(|t| t.short_name())
    }

    /// Build a list of linker arguments
    pub fn shared_object_link_args(
        &self,
        capi_config: &CApiConfig,
        libdir: &Path,
        target_dir: &Path,
    ) -> Vec<String> {
        let mut lines = Vec::new();

        let lib_name = &capi_config.library.name;
        let unix_name = capi_config.library.unix_basename();
        let version = &capi_config.library.version;

        let major = version.major;
        let minor = version.minor;
        let patch = version.patch;

        let os = &self.os;
        let env = &self.env;

        let sover = capi_config.library.sover();

        match self.family() {
            Some(TargetFamily::Elf) => match os.as_str() {
                "android" => lines.push(format!("-Wl,-soname,{unix_name}.so")),
                // `none` and Emscripten don't support soname or other dynamic
                // linking flags (yet). See:
                // https://github.com/emscripten-core/emscripten/blob/3.1.39/emcc.py#L92-L94
                "none" | "emscripten" => {}
                _ => lines.push(if capi_config.library.versioning {
                    format!("-Wl,-soname,{unix_name}.so.{sover}")
                } else {
                    format!("-Wl,-soname,{unix_name}.so")
                }),
            },
            Some(TargetFamily::Apple) => {
                let line = if capi_config.library.versioning {
                    format!("-Wl,-install_name,{1}/{0}.{5}.dylib,-current_version,{2}.{3}.{4},-compatibility_version,{5}",
                            unix_name, libdir.display(), major, minor, patch, sover)
                } else {
                    format!(
                        "-Wl,-install_name,{1}/{0}.dylib",
                        unix_name,
                        libdir.display()
                    )
                };
                lines.push(line);
                // Enable larger LC_RPATH and install_name entries
                lines.push("-Wl,-headerpad_max_install_names".to_string());
            }
            // This is only set up to work on GNU toolchain versions of Rust.
            Some(TargetFamily::Windows) if env == "gnu" => lines.push(format!(
                "-Wl,--output-def,{}",
                target_dir.join(format!("{lib_name}.def")).display()
            )),
            Some(TargetFamily::Cygwin) => lines.push(format!(
                "-Wl,--output-def,{}",
                target_dir.join(format!("{lib_name}.def")).display()
            )),
            _ => {}
        }

        lines
    }

    fn is_freebsd(&self) -> bool {
        self.os.eq_ignore_ascii_case("freebsd")
    }

    fn is_haiku(&self) -> bool {
        self.os.eq_ignore_ascii_case("haiku")
    }

    fn is_windows(&self) -> bool {
        self.os.eq_ignore_ascii_case("windows")
    }

    pub fn default_libdir(&self) -> PathBuf {
        if self.is_freebsd() {
            return "lib".into();
        }

        if PathBuf::from("/etc/debian_version").exists() {
            // cross support - if the explicit target matches what Debian sets when cross building,
            // proceed with the Multi-Arch compatible lib dir. if it doesn't match (different
            // target, or env var not set) proceed with the generic "lib"
            if self.is_target_overridden {
                let debian_target = std::env::var("DEB_HOST_RUST_TYPE").ok();
                if debian_target.as_deref() != self.name() {
                    return "lib".into();
                }
            }
            let pc = std::process::Command::new("dpkg-architecture")
                .arg("-qDEB_HOST_MULTIARCH")
                .output();
            if let std::result::Result::Ok(v) = pc {
                if v.status.success() {
                    let archpath = String::from_utf8_lossy(&v.stdout);
                    return format!("lib/{}", archpath.trim()).into();
                }
            }
        }

        if self.is_target_overridden {
            return "lib".into();
        }

        if consts::ARCH.eq_ignore_ascii_case(&self.arch)
            && consts::OS.eq_ignore_ascii_case(&self.os)
        {
            let usr_lib64 = PathBuf::from("/usr/lib64");
            if usr_lib64.exists() && !usr_lib64.is_symlink() {
                return "lib64".into();
            }
        }

        "lib".into()
    }

    pub fn default_prefix(&self) -> PathBuf {
        if self.is_windows() {
            "c:/".into()
        } else if self.is_haiku() {
            "/boot/system/non-packaged".into()
        } else {
            "/usr/local".into()
        }
    }

    pub fn default_datadir(&self) -> PathBuf {
        if self.is_haiku() {
            return "data".into();
        }
        "share".into()
    }

    pub fn default_includedir(&self) -> PathBuf {
        if self.is_haiku() {
            return "develop/headers".into();
        }
        "include".into()
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn target(os: &str, env: &str) -> Target {
        Target {
            is_target_overridden: false,
            arch: "x86_64".into(),
            os: os.into(),
            env: env.into(),
            cfg: Vec::new(),
            target: None,
        }
    }

    fn capi_config() -> CApiConfig {
        CApiConfig {
            header: crate::build::HeaderCApiConfig {
                name: "example".into(),
                subdirectory: "example".into(),
                generation: true,
                enabled: true,
                emit_version_constants: true,
            },
            pkg_config: crate::build::PkgConfigCApiConfig {
                name: "example".into(),
                filename: "example".into(),
                description: String::new(),
                version: "1.2.3".into(),
                requires: None,
                requires_private: None,
                cflags: None,
                strip_include_path_components: 0,
            },
            library: crate::build::LibraryCApiConfig {
                name: "example".into(),
                version: semver::Version::parse("1.2.3").unwrap(),
                install_subdir: None,
                versioning: true,
                version_suffix_components: None,
                import_library: true,
                rustflags: Vec::new(),
                plugin: false,
            },
            install: Default::default(),
            cmake: None,
        }
    }

    #[test]
    fn shared_object_link_args_cover_target_families() {
        let config = capi_config();
        let libdir = std::path::Path::new("lib");
        let target_dir = std::path::Path::new("out");

        assert_eq!(
            target("linux", "gnu").shared_object_link_args(&config, libdir, target_dir),
            vec!["-Wl,-soname,libexample.so.1".to_string()]
        );
        assert_eq!(
            target("android", "").shared_object_link_args(&config, libdir, target_dir),
            vec!["-Wl,-soname,libexample.so".to_string()]
        );
        assert!(target("none", "")
            .shared_object_link_args(&config, libdir, target_dir)
            .is_empty());
        assert!(target("emscripten", "")
            .shared_object_link_args(&config, libdir, target_dir)
            .is_empty());

        assert_eq!(
            target("macos", "").shared_object_link_args(&config, libdir, target_dir),
            vec![
                "-Wl,-install_name,lib/libexample.1.dylib,-current_version,1.2.3,-compatibility_version,1".to_string(),
                "-Wl,-headerpad_max_install_names".to_string(),
            ]
        );

        let mut unversioned = capi_config();
        unversioned.library.versioning = false;
        assert_eq!(
            target("linux", "gnu").shared_object_link_args(&unversioned, libdir, target_dir),
            vec!["-Wl,-soname,libexample.so".to_string()]
        );
        assert_eq!(
            target("ios", "").shared_object_link_args(&unversioned, libdir, target_dir),
            vec![
                "-Wl,-install_name,lib/libexample.dylib".to_string(),
                "-Wl,-headerpad_max_install_names".to_string(),
            ]
        );

        let expected_def = format!(
            "-Wl,--output-def,{}",
            target_dir.join("example.def").display()
        );
        assert_eq!(
            target("windows", "gnu").shared_object_link_args(&config, libdir, target_dir),
            vec![expected_def.clone()]
        );
        assert_eq!(
            target("cygwin", "").shared_object_link_args(&config, libdir, target_dir),
            vec![expected_def]
        );
        assert!(target("windows", "msvc")
            .shared_object_link_args(&config, libdir, target_dir)
            .is_empty());
        assert!(target("solaris", "")
            .shared_object_link_args(&config, libdir, target_dir)
            .is_empty());
    }

    #[test]
    fn family_covers_supported_oses() {
        for os in [
            "none",
            "linux",
            "freebsd",
            "dragonfly",
            "netbsd",
            "android",
            "haiku",
            "illumos",
            "openbsd",
            "emscripten",
            "hurd",
        ] {
            assert_eq!(TargetFamily::from_os(os), Some(TargetFamily::Elf), "{os}");
        }
        for os in ["macos", "ios", "tvos", "visionos"] {
            assert_eq!(TargetFamily::from_os(os), Some(TargetFamily::Apple), "{os}");
        }
        assert_eq!(
            TargetFamily::from_os("windows"),
            Some(TargetFamily::Windows)
        );
        assert_eq!(TargetFamily::from_os("cygwin"), Some(TargetFamily::Cygwin));
        assert_eq!(TargetFamily::from_os("solaris"), None);
    }
}
