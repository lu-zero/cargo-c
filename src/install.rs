use anyhow::Context as _;
use clap::ArgMatches;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use cargo::workspace::Workspace;
use cargo_util::paths::{self, create_dir_all};

use crate::build::*;
use crate::build_targets::BuildTargets;
use crate::gen::cmake as cmake_gen;
use crate::target::{Target, TargetFamily};

pub fn copy<P: AsRef<Path>, Q: AsRef<Path>>(ws: &Workspace, from: P, to: Q) -> anyhow::Result<u64> {
    ws.gctx().shell().verbose(|shell| {
        shell.status(
            "Copying",
            format!("{} to {}", from.as_ref().display(), to.as_ref().display()),
        )
    })?;

    paths::copy(from, to)
}

fn append_to_destdir(destdir: Option<&Path>, path: &Path) -> PathBuf {
    if let Some(destdir) = destdir {
        let mut joined = destdir.to_path_buf();
        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => {}
                _ => joined.push(component),
            };
        }
        joined
    } else {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod install_layout_tests {
    use super::*;
    use crate::build::{
        HeaderCApiConfig, InstallCApiConfig, LibraryCApiConfig, PkgConfigCApiConfig,
    };
    use crate::target::Target;
    use semver::Version;

    fn capi_config(plugin: bool, install_subdir: Option<&str>) -> CApiConfig {
        CApiConfig {
            header: HeaderCApiConfig {
                name: "foo".into(),
                subdirectory: "foo".into(),
                generation: true,
                enabled: true,
                emit_version_constants: true,
            },
            pkg_config: PkgConfigCApiConfig {
                name: "foo".into(),
                filename: "foo".into(),
                description: String::new(),
                version: "0.1.0".into(),
                requires: None,
                requires_private: None,
                cflags: None,
                strip_include_path_components: 0,
            },
            library: LibraryCApiConfig {
                name: "foo".into(),
                version: Version::parse("0.1.0").unwrap(),
                install_subdir: install_subdir.map(str::to_owned),
                versioning: !plugin,
                version_suffix_components: None,
                import_library: !plugin,
                rustflags: Vec::new(),
                plugin,
            },
            install: InstallCApiConfig::default(),
            cmake: None,
        }
    }

    fn install_paths() -> InstallPaths {
        InstallPaths {
            subdir_name: "foo".into(),
            destdir: None,
            prefix: "/usr".into(),
            libdir: "/usr/lib".into(),
            includedir: "/usr/include".into(),
            datadir: "/usr/share".into(),
            bindir: "/usr/bin".into(),
            pkgconfigdir: "/usr/lib/pkgconfig".into(),
        }
    }

    #[test]
    fn layout_follows_install_subdir_not_plugin() {
        assert_eq!(
            InstallLayout::from_capi_config(&capi_config(true, Some("plugins"))),
            InstallLayout::Subdir
        );
        assert_eq!(
            InstallLayout::from_capi_config(&capi_config(false, Some("plugins"))),
            InstallLayout::Subdir
        );
        assert_eq!(
            InstallLayout::from_capi_config(&capi_config(false, None)),
            InstallLayout::Standard
        );
    }

    #[test]
    fn artifact_policy_follows_plugin_not_install_subdir() {
        assert!(installs_c_library_artifacts(&capi_config(
            false,
            Some("plugins")
        )));
        assert!(installs_c_library_artifacts(&capi_config(false, None)));
        assert!(!installs_c_library_artifacts(&capi_config(
            true,
            Some("plugins")
        )));
    }

    #[test]
    fn destinations_apply_destdir_once() {
        let mut paths = install_paths();
        paths.destdir = Some("/dest".into());
        let dest = InstallDestinations::new(&paths, &capi_config(true, Some("plugins")));

        assert_eq!(dest.layout, InstallLayout::Subdir);
        assert_eq!(dest.bin, PathBuf::from("/dest/usr/bin"));
        assert_eq!(dest.lib, PathBuf::from("/dest/usr/lib/plugins"));
        assert_eq!(dest.plain_lib, PathBuf::from("/dest/usr/lib"));
        assert_eq!(dest.pc, PathBuf::from("/dest/usr/lib/pkgconfig"));
        assert_eq!(dest.include, PathBuf::from("/dest/usr/include"));
        assert_eq!(dest.data, PathBuf::from("/dest/usr/share"));
    }

    #[test]
    fn none_target_static_output_name_does_not_panic() {
        let target = Target {
            is_target_overridden: false,
            arch: String::new(),
            os: "none".into(),
            env: String::new(),
            cfg: Vec::new(),
            target: None,
        };
        let build_targets = BuildTargets::new(
            "foo",
            &target,
            Path::new("/out"),
            LibraryTypes {
                staticlib: true,
                cdylib: false,
                rlib: false,
            },
            &capi_config(false, None),
            false,
        )
        .unwrap();

        assert_eq!(build_targets.static_output_file_name().unwrap(), "libfoo.a");
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    #[test]
    fn append_to_destdir() {
        assert_eq!(
            super::append_to_destdir(Some(Path::new(r"/foo")), &PathBuf::from(r"/bar/./..")),
            PathBuf::from(r"/foo/bar/./..")
        );

        assert_eq!(
            super::append_to_destdir(Some(Path::new(r"foo")), &PathBuf::from(r"bar")),
            PathBuf::from(r"foo/bar")
        );

        assert_eq!(
            super::append_to_destdir(Some(Path::new(r"")), &PathBuf::from(r"")),
            PathBuf::from(r"")
        );

        if cfg!(windows) {
            assert_eq!(
                super::append_to_destdir(Some(Path::new(r"X:\foo")), &PathBuf::from(r"Y:\bar")),
                PathBuf::from(r"X:\foo\bar")
            );

            assert_eq!(
                super::append_to_destdir(Some(Path::new(r"A:\foo")), &PathBuf::from(r"B:bar")),
                PathBuf::from(r"A:\foo\bar")
            );

            assert_eq!(
                super::append_to_destdir(Some(Path::new(r"\foo")), &PathBuf::from(r"\bar")),
                PathBuf::from(r"\foo\bar")
            );

            assert_eq!(
                super::append_to_destdir(
                    Some(Path::new(r"C:\dest")),
                    Path::new(r"\\server\share\foo\bar")
                ),
                PathBuf::from(r"C:\\dest\\foo\\bar")
            );
        }
    }
}

pub(crate) enum LibType {
    So,
    Dylib,
    Windows,
}

impl LibType {
    pub(crate) fn from_build_targets(build_targets: &BuildTargets) -> Option<Self> {
        let target = &build_targets.target;
        match target.family() {
            Some(TargetFamily::Elf) => Some(LibType::So),
            Some(TargetFamily::Apple) => Some(LibType::Dylib),
            Some(TargetFamily::Windows | TargetFamily::Cygwin) => Some(LibType::Windows),
            None => None,
        }
    }
}

pub(crate) struct UnixLibNames {
    canonical: String,
    with_main_ver: String,
    with_full_ver: String,
}

impl UnixLibNames {
    pub(crate) fn new(lib_type: LibType, library: &LibraryCApiConfig) -> Option<Self> {
        let lib_version = &library.version;
        let main_version = library.sover();
        let base = library.unix_basename();

        match lib_type {
            LibType::So => {
                let lib = format!("{base}.so");
                let lib_with_full_ver = format!(
                    "{}.{}.{}.{}",
                    lib, lib_version.major, lib_version.minor, lib_version.patch
                );
                let lib_with_main_ver = format!("{lib}.{main_version}");

                Some(Self {
                    canonical: lib,
                    with_main_ver: lib_with_main_ver,
                    with_full_ver: lib_with_full_ver,
                })
            }
            LibType::Dylib => {
                let lib = format!("{base}.dylib");
                let lib_with_main_ver = format!("{base}.{main_version}.dylib");

                let lib_with_full_ver = format!(
                    "{}.{}.{}.{}.dylib",
                    base, lib_version.major, lib_version.minor, lib_version.patch
                );
                Some(Self {
                    canonical: lib,
                    with_main_ver: lib_with_main_ver,
                    with_full_ver: lib_with_full_ver,
                })
            }
            LibType::Windows => None,
        }
    }

    /// The file the shared library is installed as.
    pub(crate) fn installed_file(&self, versioning: bool) -> &str {
        if versioning {
            &self.with_full_ver
        } else {
            &self.canonical
        }
    }

    /// The name the linker records (SONAME, or the file of the install name).
    pub(crate) fn linked_file(&self, versioning: bool) -> &str {
        if versioning {
            &self.with_main_ver
        } else {
            &self.canonical
        }
    }

    fn links(&self, install_path_lib: &Path) -> anyhow::Result<()> {
        let link = |name: &str| -> anyhow::Result<()> {
            let destination = install_path_lib.join(name);
            let mut ln_sf = std::process::Command::new("ln");
            ln_sf.arg("-sf").arg(&self.with_full_ver).arg(&destination);
            let status = ln_sf.status().with_context(|| {
                format!(
                    "failed to create library symlink `{}`",
                    destination.display()
                )
            })?;
            anyhow::ensure!(
                status.success(),
                "failed to create library symlink `{}`: `ln -sf` exited with {status}",
                destination.display()
            );
            Ok(())
        };

        if self.with_main_ver != self.with_full_ver {
            link(&self.with_main_ver)?;
        }
        link(&self.canonical)
    }

    pub(crate) fn install(
        &self,
        ws: &Workspace,
        capi_config: &CApiConfig,
        shared_lib: &Path,
        install_path_lib: &Path,
    ) -> anyhow::Result<()> {
        if capi_config.library.versioning {
            copy(ws, shared_lib, install_path_lib.join(&self.with_full_ver))?;
            self.links(install_path_lib)?;
        } else {
            copy(ws, shared_lib, install_path_lib.join(&self.canonical))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod unix_lib_names_tests {
    use super::*;
    use crate::build::{LibraryCApiConfig, VersionSuffix};
    use semver::Version;

    fn lib(plugin: bool) -> LibraryCApiConfig {
        LibraryCApiConfig {
            name: "pam_cgroup".into(),
            version: Version::parse("0.1.0").unwrap(),
            install_subdir: plugin.then(|| "security".into()),
            versioning: !plugin,
            version_suffix_components: None,
            import_library: true,
            rustflags: vec![],
            plugin,
        }
    }

    #[test]
    fn so_keeps_lib_prefix_by_default() {
        let n = UnixLibNames::new(LibType::So, &lib(false)).unwrap();
        assert_eq!(n.canonical, "libpam_cgroup.so");
    }

    #[test]
    fn plugin_so_has_no_lib_prefix() {
        let n = UnixLibNames::new(LibType::So, &lib(true)).unwrap();
        assert_eq!(n.canonical, "pam_cgroup.so");
    }

    #[test]
    fn plugin_dylib_has_no_lib_prefix() {
        let n = UnixLibNames::new(LibType::Dylib, &lib(true)).unwrap();
        assert_eq!(n.canonical, "pam_cgroup.dylib");
    }

    #[cfg(unix)]
    fn assert_links_fail(version_suffix_components: Option<VersionSuffix>, name: &str) {
        let dir = std::env::temp_dir().join(format!("cargo-c-links-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let install_path_lib = dir.join("regular-file");
        std::fs::write(&install_path_lib, b"not a directory").unwrap();

        let mut library = lib(false);
        library.version_suffix_components = version_suffix_components;
        let names = UnixLibNames::new(LibType::So, &library).unwrap();
        let error = names.links(&install_path_lib).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("failed to create library symlink"),
            "{error}"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn links_report_main_version_symlink_failure() {
        assert_links_fail(None, "main");
    }

    #[cfg(unix)]
    #[test]
    fn links_report_canonical_symlink_failure() {
        assert_links_fail(Some(VersionSuffix::MajorMinorPatch), "canonical");
    }
}

/// Shared-library and debug-info destination layout relative to `$PREFIX`.
///
/// This is independent of `plugin`: ordinary C libraries can also use an
/// explicit `install_subdir`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallLayout {
    Standard,
    Subdir,
}

impl InstallLayout {
    pub(crate) fn from_capi_config(capi_config: &CApiConfig) -> Self {
        if capi_config.library.install_subdir.is_some() {
            Self::Subdir
        } else {
            Self::Standard
        }
    }
}

/// Whether this configuration installs pkg-config and static-library artifacts.
fn installs_c_library_artifacts(capi_config: &CApiConfig) -> bool {
    !capi_config.library.plugin
}

/// All destdir-adjusted destinations for one package, computed once.
pub(crate) struct InstallDestinations {
    pub layout: InstallLayout,
    pub bin: PathBuf,
    pub lib: PathBuf,
    /// Toolchain-wide Rust stdlib artifacts always go in `$PREFIX/lib`.
    pub plain_lib: PathBuf,
    pub pc: PathBuf,
    pub include: PathBuf,
    pub data: PathBuf,
}

impl InstallDestinations {
    pub(crate) fn new(paths: &InstallPaths, capi_config: &CApiConfig) -> Self {
        let destdir = paths.destdir.as_deref();
        Self {
            layout: InstallLayout::from_capi_config(capi_config),
            bin: append_to_destdir(destdir, &paths.bindir),
            lib: append_to_destdir(destdir, &paths.lib_install_dir(capi_config)),
            plain_lib: append_to_destdir(destdir, &paths.libdir),
            pc: append_to_destdir(destdir, &paths.pkgconfigdir),
            include: append_to_destdir(destdir, &paths.includedir),
            data: append_to_destdir(destdir, &paths.datadir),
        }
    }
}

pub fn cinstall(ws: &Workspace, packages: &[CPackage]) -> anyhow::Result<()> {
    // The stdlib is toolchain-wide: install each artifact once per destination.
    let mut stdlib_installs: HashSet<(PathBuf, PathBuf)> = HashSet::new();

    for pkg in packages {
        let capi_config = &pkg.capi_config;
        let build_targets = &pkg.build_targets;
        let dest = InstallDestinations::new(&pkg.install_paths, capi_config);

        create_dir_all(&dest.lib)?;
        if installs_c_library_artifacts(capi_config) {
            create_dir_all(&dest.pc)?;

            ws.gctx().shell().status("Installing", "pkg-config file")?;

            copy(
                ws,
                &build_targets.pc,
                dest.pc
                    .join(path_file_name(&build_targets.pc, "pkg-config output")?),
            )?;
        }

        if capi_config.header.enabled {
            ws.gctx().shell().status("Installing", "header file")?;
            for (from, to) in build_targets.extra.include.iter() {
                let to = dest.include.join(to);
                create_dir_all(path_parent(&to, "install destination")?)?;
                copy(ws, from, to)?;
            }
        }

        if !build_targets.extra.data.is_empty() {
            ws.gctx().shell().status("Installing", "data file")?;
            for (from, to) in build_targets.extra.data.iter() {
                let to = dest.data.join(to);
                create_dir_all(path_parent(&to, "install destination")?)?;
                copy(ws, from, to)?;
            }
        }

        if let Some(cmake) = capi_config.enabled_cmake_config() {
            ws.gctx()
                .shell()
                .status("Installing", "CMake package files")?;
            // Built next to the pkg-config file.
            let built = path_parent(&build_targets.pc, "pkg-config output")?;
            let install_path_cmake = append_to_destdir(
                pkg.install_paths.destdir.as_deref(),
                &cmake_gen::install_dir(&pkg.install_paths.libdir, &cmake.name),
            );
            create_dir_all(&install_path_cmake)?;
            for file in [
                cmake_gen::config_file_name(&cmake.name),
                cmake_gen::version_file_name(&cmake.name),
            ] {
                copy(ws, built.join(&file), install_path_cmake.join(&file))?;
            }
        }

        if let Some(ref static_lib) = build_targets.static_lib {
            if installs_c_library_artifacts(capi_config) {
                ws.gctx().shell().status("Installing", "static library")?;
                let file_name = build_targets.static_output_file_name().ok_or_else(|| {
                    anyhow::anyhow!(
                        "static library output for package `{}` has no file name",
                        capi_config.library.name
                    )
                })?;

                copy(ws, static_lib, dest.lib.join(file_name))?;
            }
        }

        if let Some(ref shared_lib) = build_targets.shared_lib {
            ws.gctx().shell().status("Installing", "shared library")?;

            let lib_type = LibType::from_build_targets(build_targets).ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot install shared library for unsupported target {}-{}",
                    build_targets.target.os,
                    build_targets.target.env
                )
            })?;
            match lib_type {
                LibType::So | LibType::Dylib => {
                    let lib =
                        UnixLibNames::new(lib_type, &capi_config.library).ok_or_else(|| {
                            anyhow::anyhow!(
                                "cannot determine Unix library names for package `{}`",
                                capi_config.library.name
                            )
                        })?;
                    lib.install(ws, capi_config, shared_lib, &dest.lib)?;
                }
                LibType::Windows => {
                    let lib_name = build_targets.shared_output_file_name().ok_or_else(|| {
                        anyhow::anyhow!(
                            "shared library output for package `{}` has no file name",
                            capi_config.library.name
                        )
                    })?;

                    match dest.layout {
                        InstallLayout::Standard => {
                            create_dir_all(&dest.bin)?;
                            copy(ws, shared_lib, dest.bin.join(lib_name))?;
                        }
                        InstallLayout::Subdir => {
                            copy(ws, shared_lib, dest.lib.join(lib_name))?;
                        }
                    }
                    if capi_config.library.import_library {
                        let impl_lib = build_targets.impl_lib.as_ref().ok_or_else(|| {
                            anyhow::anyhow!(
                                "package `{}` enables `import_library` but has no import library output",
                                capi_config.library.name
                            )
                        })?;
                        let impl_lib_name = path_file_name(impl_lib, "import library output")?;
                        copy(ws, impl_lib, dest.lib.join(impl_lib_name))?;
                        let def = build_targets.def.as_ref().ok_or_else(|| {
                            anyhow::anyhow!(
                                "package `{}` enables `import_library` but has no definition output",
                                capi_config.library.name
                            )
                        })?;
                        let def_name = path_file_name(def, "definition output")?;
                        copy(ws, def, dest.lib.join(def_name))?;
                    }
                }
            }
        }

        if let Some(stdlib) = &pkg.dynamic_stdlib {
            stdlib_installs.insert((
                stdlib.clone(),
                dest.plain_lib
                    .join(path_file_name(stdlib, "Rust standard library output")?),
            ));
        }

        if let Some(dll) = &pkg.dynamic_stdlib_dll {
            stdlib_installs.insert((
                dll.clone(),
                dest.bin
                    .join(path_file_name(dll, "Rust standard library DLL")?),
            ));
        }

        if let Some(pdb) = &pkg.dynamic_stdlib_pdb {
            stdlib_installs.insert((
                pdb.clone(),
                dest.bin
                    .join(path_file_name(pdb, "Rust standard library PDB")?),
            ));
        }

        if let Some(ref debug_info) = build_targets.debug_info {
            if debug_info.exists() {
                ws.gctx()
                    .shell()
                    .status("Installing", "debugging information")?;

                let destination_path = match dest.layout {
                    InstallLayout::Standard => {
                        build_targets.debug_info_file_name(&dest.bin, &dest.lib)
                    }
                    InstallLayout::Subdir => {
                        build_targets.debug_info_file_name(&dest.lib, &dest.lib)
                    }
                }
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "cannot determine debugging information destination for package `{}`",
                        capi_config.library.name
                    )
                })?;

                create_dir_all(path_parent(
                    &destination_path,
                    "debugging information destination",
                )?)?;
                if debug_info.is_dir() {
                    let files = debug_info.read_dir()?.collect::<Result<Vec<_>, _>>()?;
                    for f in files.iter() {
                        let src = f.path();
                        let file_name = src.strip_prefix(debug_info)?;
                        let dst = destination_path.join(file_name);
                        match std::fs::create_dir_all(path_parent(
                            &dst,
                            "debugging information destination",
                        )?) {
                            Ok(()) => Ok(()),
                            Err(v) => {
                                if v.kind() == ErrorKind::AlreadyExists {
                                    Ok(())
                                } else {
                                    Err(v)
                                }
                            }
                        }?;
                        copy(ws, src, dst)?;
                    }
                } else {
                    copy(ws, debug_info, destination_path)?;
                }
            } else {
                ws.gctx()
                    .shell()
                    .verbose(|shell| shell.status("Absent", "debugging information"))?;
            }
        }
    }

    if !stdlib_installs.is_empty() {
        ws.gctx()
            .shell()
            .status("Installing", "Rust standard library")?;
        for (from, to) in stdlib_installs {
            create_dir_all(path_parent(&to, "Rust standard library destination")?)?;
            copy(ws, from, to)?;
        }
    }

    Ok(())
}

#[derive(Debug, Hash, Clone)]
pub struct InstallPaths {
    pub subdir_name: PathBuf,
    pub destdir: Option<PathBuf>,
    pub prefix: PathBuf,
    pub libdir: PathBuf,
    pub includedir: PathBuf,
    pub datadir: PathBuf,
    pub bindir: PathBuf,
    pub pkgconfigdir: PathBuf,
}

fn get_path_or(args: &ArgMatches, id: &str, f: impl FnOnce() -> PathBuf) -> PathBuf {
    if matches!(
        args.value_source(id),
        Some(clap::parser::ValueSource::DefaultValue)
    ) {
        f()
    } else {
        args.get_one::<PathBuf>(id).unwrap().to_owned()
    }
}

impl InstallPaths {
    pub fn lib_install_dir(&self, capi_config: &CApiConfig) -> PathBuf {
        let mut lib_install_dir = self.libdir.clone();
        if let Some(subdir) = &capi_config.library.install_subdir {
            lib_install_dir.push(subdir);
        }

        lib_install_dir
    }

    pub fn new(
        _name: &str,
        rustc_target: &Target,
        args: &ArgMatches,
        capi_config: &CApiConfig,
    ) -> Self {
        let destdir = args.get_one::<PathBuf>("destdir").map(PathBuf::from);
        let prefix = get_path_or(args, "prefix", || rustc_target.default_prefix());
        let libdir = prefix.join(get_path_or(args, "libdir", || {
            rustc_target.default_libdir()
        }));
        let includedir = prefix.join(get_path_or(args, "includedir", || {
            rustc_target.default_includedir()
        }));
        let datarootdir = prefix.join(get_path_or(args, "datarootdir", || {
            rustc_target.default_datadir()
        }));
        let datadir = args
            .get_one::<PathBuf>("datadir")
            .map(|d| prefix.join(d))
            .unwrap_or_else(|| datarootdir.clone());

        let subdir_name = PathBuf::from(&capi_config.header.subdirectory);

        let bindir = prefix.join(args.get_one::<PathBuf>("bindir").unwrap());
        let pkgconfigdir = args
            .get_one::<PathBuf>("pkgconfigdir")
            .map(|d| prefix.join(d))
            .unwrap_or_else(|| libdir.join("pkgconfig"));

        InstallPaths {
            subdir_name,
            destdir,
            prefix,
            libdir,
            includedir,
            datadir,
            bindir,
            pkgconfigdir,
        }
    }
}
