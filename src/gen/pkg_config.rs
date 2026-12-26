#![allow(dead_code)]

use cargo::workspace::Workspace;
use cargo_util::paths::write;

use crate::build::CApiConfig;
use crate::install::InstallPaths;
use std::path::{Component, Path, PathBuf};

fn canonicalize<P: AsRef<Path>>(path: P) -> String {
    let path = path.as_ref();
    if path.as_os_str().is_empty() {
        return String::from("/");
    }

    let mut normal = PathBuf::new();
    let mut first = true;
    for component in path.components() {
        match component {
            Component::CurDir => {
                if first && !path.has_root() {
                    normal.push(".");
                }
            }
            Component::ParentDir => {
                // CurDir is a no-op, including when it precedes a parent.
                while matches!(normal.components().next_back(), Some(Component::CurDir)) {
                    normal.pop();
                }

                // A pkg-config variable is expanded after this lexical
                // normalization, so its depth is unknown and must not be
                // popped. Real path components retain the usual meaning.
                let poppable = match normal.components().next_back() {
                    Some(Component::Normal(name)) => {
                        let name = name.to_string_lossy();
                        !(name.starts_with("${") && name.ends_with('}'))
                    }
                    _ => false,
                };
                if poppable {
                    normal.pop();
                } else {
                    let at_root = normal.has_root()
                        && normal.components().all(|component| {
                            matches!(component, Component::Prefix(_) | Component::RootDir)
                        });
                    if !at_root {
                        normal.push("..");
                    }
                }
            }
            _ => normal.push(component),
        }
        first = false;
    }

    if normal.as_os_str().is_empty() {
        if path.has_root() {
            String::from("/")
        } else {
            String::from(".")
        }
    } else {
        let rendered = normal.to_string_lossy();
        if cfg!(windows) {
            rendered.replace('\\', "/")
        } else {
            rendered.into_owned()
        }
    }
}

/// Strip include-path components for both pkg-config and CMake. The
/// historical pkg-config fallback is an empty path, which `canonicalize`
/// renders as `/`; return that path directly for the CMake consumer too.
pub(crate) fn strip_include_path(path: &Path, components: usize) -> PathBuf {
    match path.ancestors().nth(components) {
        Some(path) if !path.as_os_str().is_empty() => path.to_path_buf(),
        _ => PathBuf::from("/"),
    }
}

#[derive(Debug, Clone)]
pub struct PkgConfig {
    prefix: PathBuf,
    exec_prefix: PathBuf,
    includedir: PathBuf,
    libdir: PathBuf,

    name: String,
    description: String,
    version: String,

    requires: Vec<String>,
    requires_private: Vec<String>,

    /// `-L` search paths, always rendered before `libs`.
    search_paths: Vec<String>,
    libs: Vec<String>,
    libs_private: Vec<String>,

    cflags: Vec<String>,

    conflicts: Vec<String>,
}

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

    pub fn render(&self) -> String {
        // writing to a String only fails on OOM, which we disregard
        self.render_help(String::with_capacity(1024)).unwrap()
    }

    fn render_help<W: core::fmt::Write>(&self, mut w: W) -> Result<W, core::fmt::Error> {
        writeln!(w, "prefix={}", canonicalize(&self.prefix))?;
        writeln!(w, "exec_prefix={}", canonicalize(&self.exec_prefix))?;
        writeln!(w, "libdir={}", canonicalize(&self.libdir))?;
        writeln!(w, "includedir={}", canonicalize(&self.includedir))?;

        writeln!(w)?;

        writeln!(w, "Name: {}", self.name)?;
        writeln!(w, "Description: {}", self.description.replace('\n', " "))?; // avoid endlines
        writeln!(w, "Version: {}", self.version)?;
        let libs = self
            .search_paths
            .iter()
            .chain(&self.libs)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        writeln!(w, "Libs: {libs}")?;
        writeln!(w, "Cflags: {}", self.cflags.join(" "))?;

        if !self.libs_private.is_empty() {
            writeln!(w, "Libs.private: {}", self.libs_private.join(" "))?;
        }

        if !self.requires.is_empty() {
            writeln!(w, "Requires: {}", self.requires.join(", "))?;
        }

        if !self.requires_private.is_empty() {
            let joined = self.requires_private.join(", ");
            writeln!(w, "Requires.private: {joined}")?;
        }

        Ok(w)
    }
}

fn build_pc_file(name: &str, root_output: &Path, pc: &PkgConfig) -> anyhow::Result<()> {
    let pc_path = root_output.join(format!("{name}.pc"));
    let buf = pc.render();

    write(pc_path, buf)
}

pub(crate) fn build_pc_files(
    ws: &Workspace,
    filename: &str,
    root_output: &Path,
    pc: &PkgConfig,
) -> anyhow::Result<()> {
    ws.gctx().shell().status("Building", "pkg-config files")?;
    build_pc_file(filename, root_output, pc)?;
    let pc_uninstalled = pc.uninstalled(root_output);
    build_pc_file(
        &format!("{filename}-uninstalled"),
        root_output,
        &pc_uninstalled,
    )
}

#[cfg(test)]
mod test {
    use super::*;
    use semver::Version;

    #[test]
    fn include_path_stripping_has_a_shared_fallback() {
        let path = Path::new("/usr/include/foo");
        assert_eq!(
            strip_include_path(path, 0),
            PathBuf::from("/usr/include/foo")
        );
        assert_eq!(strip_include_path(path, 1), PathBuf::from("/usr/include"));
        assert_eq!(strip_include_path(path, 3), PathBuf::from("/"));
        assert_eq!(strip_include_path(path, 99), PathBuf::from("/"));
        assert_eq!(
            strip_include_path(Path::new("${includedir}/foo"), 2),
            PathBuf::from("/")
        );
        assert_eq!(
            strip_include_path(Path::new("${includedir}/foo"), 99),
            PathBuf::from("/")
        );
    }

    fn sample_capi_config(install_subdir: Option<&str>) -> CApiConfig {
        CApiConfig {
            header: crate::build::HeaderCApiConfig {
                name: "foo".into(),
                subdirectory: "".into(),
                generation: true,
                enabled: true,
                emit_version_constants: true,
            },
            pkg_config: crate::build::PkgConfigCApiConfig {
                name: "foo".into(),
                filename: "foo".into(),
                description: "".into(),
                version: "0.1".into(),
                requires: None,
                requires_private: None,
                cflags: None,
                strip_include_path_components: 0,
            },
            library: crate::build::LibraryCApiConfig {
                name: "foo".into(),
                version: Version::parse("0.1.0").unwrap(),
                install_subdir: install_subdir.map(str::to_owned),
                versioning: true,
                version_suffix_components: None,
                import_library: true,
                rustflags: Vec::default(),
                plugin: false,
            },
            install: Default::default(),
            cmake: None,
        }
    }

    #[test]
    fn simple() {
        let mut config = sample_capi_config(None);
        config.pkg_config.requires = Some("somelib, someotherlib".into());
        config.pkg_config.requires_private = Some("someprivatelib >= 1.0".into());
        let mut pkg = PkgConfig::new("foo", &config);
        pkg.add_lib("-lbar").add_cflag("-DFOO");

        let expected = concat!(
            "prefix=/usr/local\n",
            "exec_prefix=${prefix}\n",
            "libdir=${exec_prefix}/lib\n",
            "includedir=${prefix}/include\n",
            "\n",
            "Name: foo\n",
            "Description: \n",
            "Version: 0.1\n",
            "Libs: -L${libdir} -lfoo -lbar\n",
            "Cflags: -I${includedir} -DFOO\n",
            "Requires: somelib, someotherlib\n",
            "Requires.private: someprivatelib >= 1.0\n",
        );

        assert_eq!(expected, pkg.render());
    }

    #[test]
    fn stdlib_search_path_with_install_subdir() {
        let mut pkg = PkgConfig::new("foo", &sample_capi_config(Some("plugindir")));

        pkg.add_plain_libdir()
            .add_lib("-l:libstd-deadbeef.so")
            .add_plain_libdir();

        let rendered = pkg.render();
        assert!(
            rendered
                .contains("Libs: -L${libdir}/plugindir -L${libdir} -lfoo -l:libstd-deadbeef.so\n"),
            "unexpected .pc contents:\n{rendered}"
        );
        assert_eq!(rendered.matches("-L${libdir} ").count(), 1);

        let uninstalled = pkg.uninstalled(Path::new("/build")).render();
        assert!(
            uninstalled.contains("Libs: -L${prefix} -L${libdir} -lfoo -l:libstd-deadbeef.so\n"),
            "unexpected uninstalled .pc contents:\n{uninstalled}"
        );
    }

    #[test]
    fn set_libs_and_uninstalled_preserve_search_paths() {
        let mut pkg = PkgConfig::new("foo", &sample_capi_config(Some("plugindir")));
        pkg.set_libs("-lbar");

        let uninstalled = pkg.uninstalled(Path::new("/build"));
        assert_eq!(
            uninstalled
                .render()
                .matches("Libs: -L${prefix} -lbar\n")
                .count(),
            1
        );

        let mut with_plain = uninstalled;
        with_plain.add_plain_libdir();
        assert_eq!(
            with_plain
                .render()
                .matches("Libs: -L${prefix} -L${libdir} -lbar\n")
                .count(),
            1
        );
    }

    fn config_with_cflags(header_enabled: bool, cflags: Option<&str>) -> CApiConfig {
        let mut config = sample_capi_config(None);
        config.header.subdirectory = "foo-1".into();
        config.header.generation = false;
        config.header.enabled = header_enabled;
        config.pkg_config.cflags = cflags.map(String::from);
        config
    }

    #[test]
    fn configured_cflags_follow_the_include_path() {
        let pkg = PkgConfig::new(
            "foo",
            &config_with_cflags(true, Some("-DFOO_NO_BAR=1 -DFOO_API=1")),
        );
        assert!(
            pkg.render()
                .contains("Cflags: -I${includedir}/foo-1 -DFOO_NO_BAR=1 -DFOO_API=1\n"),
            "unexpected .pc contents:\n{}",
            pkg.render()
        );
    }

    #[test]
    fn configured_cflags_without_a_header() {
        let pkg = PkgConfig::new("foo", &config_with_cflags(false, Some("-DFOO_API=1")));
        assert!(
            pkg.render().contains("Cflags: -DFOO_API=1\n"),
            "unexpected .pc contents:\n{}",
            pkg.render()
        );
    }

    #[test]
    fn no_configured_cflags_leaves_the_line_unchanged() {
        assert!(PkgConfig::new("foo", &config_with_cflags(true, None))
            .render()
            .contains("Cflags: -I${includedir}/foo-1\n"));
        assert!(PkgConfig::new("foo", &config_with_cflags(false, None))
            .render()
            .contains("Cflags: \n"));
    }

    #[test]
    fn empty_library_flags_are_not_rendered() {
        let mut static_pkg = PkgConfig::new("foo", &sample_capi_config(None));
        static_pkg.add_lib("").add_lib_private("");
        let rendered = static_pkg.render();
        assert!(
            rendered.contains("Libs: -L${libdir} -lfoo\n"),
            "empty static flags must not leave a trailing space:\n{rendered}"
        );
        assert!(!rendered.contains("Libs.private:"), "{rendered}");

        let mut shared_pkg = PkgConfig::new("foo", &sample_capi_config(None));
        shared_pkg.add_lib_private("  ");
        assert!(!shared_pkg.render().contains("Libs.private:"));

        let mut non_empty = PkgConfig::new("foo", &sample_capi_config(None));
        non_empty.add_lib("-lc").add_lib_private("-lm");
        let rendered = non_empty.render();
        assert!(rendered.contains("Libs: -L${libdir} -lfoo -lc\n"));
        assert!(rendered.contains("Libs.private: -lm\n"));
    }

    #[test]
    fn parent_install_subdir_keeps_the_pkg_config_libdir_root() {
        let pkg = PkgConfig::new("foo", &sample_capi_config(Some("../other")));
        let rendered = pkg.render();
        assert!(
            rendered.contains("Libs: -L${libdir}/../other -lfoo\n"),
            "unexpected .pc contents:\n{rendered}"
        );
        assert!(!rendered.contains("-L/other"), "{rendered}");

        let absolute = PkgConfig::new("foo", &sample_capi_config(Some("/opt/lib")));
        assert!(
            absolute.render().contains("Libs: -L/opt/lib -lfoo\n"),
            "absolute install_subdir must keep replacing the logical root"
        );
    }

    mod test_canonicalize {
        use super::canonicalize;

        #[test]
        fn test_absolute_path() {
            let path = "/home/user/docs";
            let result = canonicalize(path);
            assert_eq!(result, "/home/user/docs");
        }

        #[test]
        fn test_relative_path() {
            let path = "home/user/docs";
            let result = canonicalize(path);
            assert_eq!(result, "home/user/docs");
        }

        #[test]
        fn test_current_directory() {
            let path = "/home/user/./docs";
            let result = canonicalize(path);
            assert_eq!(result, "/home/user/docs");
        }

        #[test]
        fn test_parent_directory() {
            let path = "/home/user/../docs";
            let result = canonicalize(path);
            assert_eq!(result, "/home/docs");
        }

        #[test]
        fn test_mixed_dots_and_parent_dirs() {
            let path = "/home/./user/../docs/./files";
            let result = canonicalize(path);
            assert_eq!(result, "/home/docs/files");
        }

        #[test]
        fn test_multiple_consecutive_slashes() {
            let path = "/home//user///docs";
            let result = canonicalize(path);
            assert_eq!(result, "/home/user/docs");
        }

        #[test]
        fn test_empty_path() {
            let path = "";
            let result = canonicalize(path);
            assert_eq!(result, "/");
        }

        #[test]
        fn test_single_dot() {
            let path = ".";
            let result = canonicalize(path);
            assert_eq!(result, ".");
        }

        #[test]
        fn test_single_dot_in_absolute_path() {
            let path = "/.";
            let result = canonicalize(path);
            assert_eq!(result, "/");
        }

        #[test]
        fn test_trailing_slash() {
            let path = "/home/user/docs/";
            let result = canonicalize(path);
            assert_eq!(result, "/home/user/docs");
        }

        #[test]
        fn test_dots_complex_case() {
            let path = "/a/b/./c/../d//e/./../f";
            let result = canonicalize(path);
            assert_eq!(result, "/a/b/d/f");
        }

        #[test]
        fn parent_components_preserve_variable_roots_and_relative_paths() {
            for (path, expected) in [
                ("${libdir}/../other", "${libdir}/../other"),
                ("${libdir}/../../other", "${libdir}/../../other"),
                ("${libdir}/..", "${libdir}/.."),
                ("${libdir}/foo/../../other", "${libdir}/../other"),
                ("../other", "../other"),
                ("a/../b", "b"),
                ("a/..", "."),
                ("/../other", "/other"),
                ("${libdir}/foo/../bar", "${libdir}/bar"),
            ] {
                assert_eq!(canonicalize(path), expected, "{path}");
            }
        }

        #[test]
        fn leading_current_directory_does_not_join_the_next_component() {
            assert_eq!(canonicalize("./out"), "./out");
            assert_eq!(canonicalize("./../out"), "../out");
        }

        #[cfg(windows)]
        mod windows {
            use std::path::Path;

            use super::*;

            #[test]
            fn test_canonicalize_basic_windows_path() {
                let input = Path::new(r"C:\Users\test\..\Documents");
                let expected = r"C:/Users/Documents";
                let result = canonicalize(input);
                assert_eq!(result, expected);
            }

            #[test]
            fn test_canonicalize_with_current_dir() {
                let input = Path::new(r"C:\Users\.\Documents");
                let expected = r"C:/Users/Documents";
                let result = canonicalize(input);
                assert_eq!(result, expected);
            }

            #[test]
            fn test_canonicalize_with_double_parent_dir() {
                let input = Path::new(r"C:\Users\test\..\..\Documents");
                let expected = r"C:/Documents";
                let result = canonicalize(input);
                assert_eq!(result, expected);
            }

            #[test]
            fn test_canonicalize_with_trailing_slash() {
                let input = Path::new(r"C:\Users\test\..\Documents\");
                let expected = r"C:/Users/Documents";
                let result = canonicalize(input);
                assert_eq!(result, expected);
            }

            #[test]
            fn test_canonicalize_relative_path() {
                let input = Path::new(r"Users\test\..\Documents");
                let expected = r"Users/Documents";
                let result = canonicalize(input);
                assert_eq!(result, expected);
            }

            #[test]
            fn test_canonicalize_current_dir_only() {
                let input = Path::new(r".\");
                let expected = r".";
                let result = canonicalize(input);
                assert_eq!(result, expected);
            }
        }
    }
}
