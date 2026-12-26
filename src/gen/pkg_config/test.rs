use super::syntax::canonicalize;
use super::{strip_include_path, PkgConfig};
use crate::build::CApiConfig;
use semver::Version;
use std::path::{Path, PathBuf};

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
        rendered.contains("Libs: -L${libdir}/plugindir -L${libdir} -lfoo -l:libstd-deadbeef.so\n"),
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
