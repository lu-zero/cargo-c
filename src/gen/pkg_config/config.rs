use super::syntax::{canonicalize, strip_include_path};
use super::PkgConfig;
use crate::build::CApiConfig;
use crate::install::InstallPaths;
use std::path::{Path, PathBuf};

impl PkgConfig {
    ///
    /// Build a pkgconfig structure with the following defaults:
    ///
    /// prefix=/usr/local
    /// exec_prefix=${prefix}
    /// includedir=${prefix}/include
    /// libdir=${exec_prefix}/lib
    ///
    /// Name: $name
    /// Description: $description
    /// Version: $version
    /// Cflags: -I${includedir}/$name
    /// Libs: -L${libdir} -l$name
    ///
    pub fn new(_name: &str, capi_config: &CApiConfig) -> Self {
        let requires = match &capi_config.pkg_config.requires {
            Some(reqs) => reqs.split(',').map(|s| s.trim().to_string()).collect(),
            _ => Vec::new(),
        };
        let requires_private = match &capi_config.pkg_config.requires_private {
            Some(reqs) => reqs.split(',').map(|s| s.trim().to_string()).collect(),
            _ => Vec::new(),
        };

        let mut libdir = PathBuf::new();
        libdir.push("${libdir}");
        if let Some(subdir) = &capi_config.library.install_subdir {
            libdir.push(subdir);
        }

        let search_paths = vec![format!("-L{}", canonicalize(libdir.display().to_string()))];
        let libs = vec![format!("-l{}", capi_config.library.name)];

        let mut cflags = Vec::new();
        if capi_config.header.enabled {
            let includedir = Path::new("${includedir}").join(&capi_config.header.subdirectory);
            let includedir = strip_include_path(
                &includedir,
                capi_config.pkg_config.strip_include_path_components,
            );

            cflags.push(format!("-I{}", canonicalize(includedir)));
        }
        if let Some(extra) = &capi_config.pkg_config.cflags {
            cflags.push(extra.clone());
        }

        PkgConfig {
            name: capi_config.pkg_config.name.clone(),
            description: capi_config.pkg_config.description.clone(),
            version: capi_config.pkg_config.version.clone(),

            prefix: "/usr/local".into(),
            exec_prefix: "${prefix}".into(),
            includedir: "${prefix}/include".into(),
            libdir: "${exec_prefix}/lib".into(),

            search_paths,
            libs,
            libs_private: Vec::new(),

            requires,
            requires_private,

            cflags,

            conflicts: Vec::new(),
        }
    }

    pub(crate) fn from_workspace(
        name: &str,
        install_paths: &InstallPaths,
        args: &clap::ArgMatches,
        capi_config: &CApiConfig,
    ) -> Self {
        let mut pc = PkgConfig::new(name, capi_config);

        pc.prefix.clone_from(&install_paths.prefix);
        // TODO: support exec_prefix
        if args.contains_id("includedir") {
            if let Ok(suffix) = install_paths.includedir.strip_prefix(&pc.prefix) {
                pc.includedir = PathBuf::from("${prefix}").join(suffix);
            } else {
                pc.includedir.clone_from(&install_paths.includedir);
            }
        }
        if args.contains_id("libdir") {
            if let Ok(suffix) = install_paths.libdir.strip_prefix(&pc.prefix) {
                pc.libdir = PathBuf::from("${prefix}").join(suffix);
            } else {
                pc.libdir.clone_from(&install_paths.libdir);
            }
        }
        pc
    }

    /// Rebase the initial search path onto the uninstalled prefix, preserving
    /// any additional paths.
    pub(crate) fn uninstalled(&self, output: &Path) -> Self {
        let mut uninstalled = self.clone();
        uninstalled.prefix = output.to_path_buf();
        uninstalled.includedir = "${prefix}/include".into();
        uninstalled.libdir = "${prefix}".into();
        if let Some(first) = uninstalled.search_paths.first_mut() {
            *first = "-L${prefix}".into();
        }

        uninstalled
    }

    pub fn set_description<S: AsRef<str>>(&mut self, descr: S) -> &mut Self {
        descr.as_ref().clone_into(&mut self.description);
        self
    }

    pub fn set_libs<S: AsRef<str>>(&mut self, lib: S) -> &mut Self {
        let lib = lib.as_ref();
        self.libs.clear();
        if !lib.trim().is_empty() {
            self.libs.push(lib.to_owned());
        }
        self
    }

    pub fn add_lib<S: AsRef<str>>(&mut self, lib: S) -> &mut Self {
        let lib = lib.as_ref();
        if !lib.trim().is_empty() {
            self.libs.push(lib.to_owned());
        }
        self
    }

    /// Add `${libdir}` itself as a library search path.
    ///
    /// The default search path includes `install_subdir` for this package's
    /// own library, but toolchain-wide artifacts such as a dynamically
    /// linked Rust stdlib are installed directly in `$PREFIX/lib`.
    pub fn add_plain_libdir(&mut self) -> &mut Self {
        let libdir = format!("-L{}", canonicalize("${libdir}"));
        if !self.search_paths.contains(&libdir) {
            self.search_paths.push(libdir);
        }
        self
    }

    pub fn set_libs_private<S: AsRef<str>>(&mut self, lib: S) -> &mut Self {
        let lib = lib.as_ref();
        self.libs_private.clear();
        if !lib.trim().is_empty() {
            self.libs_private.push(lib.to_owned());
        }
        self
    }

    pub fn add_lib_private<S: AsRef<str>>(&mut self, lib: S) -> &mut Self {
        let lib = lib.as_ref();
        if !lib.trim().is_empty() {
            self.libs_private.push(lib.to_owned());
        }
        self
    }

    pub fn set_cflags<S: AsRef<str>>(&mut self, flag: S) -> &mut Self {
        let flag = flag.as_ref().to_owned();
        self.cflags.clear();
        self.cflags.push(flag);
        self
    }

    pub fn add_cflag<S: AsRef<str>>(&mut self, flag: S) -> &mut Self {
        let flag = flag.as_ref();
        self.cflags.push(flag.to_owned());
        self
    }
}
