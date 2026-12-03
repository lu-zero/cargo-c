use clap::ArgMatches;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use cargo::workspace::Workspace;
use cargo_util::paths::{self, create_dir_all};

use crate::build::*;
use crate::build_targets::BuildTargets;
use crate::cmake_config_gen;
use crate::target::Target;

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
    pub(crate) fn from_build_targets(build_targets: &BuildTargets) -> Self {
        let target = &build_targets.target;
        let os = &target.os;
        let env = &target.env;

        match (os.as_str(), env.as_str()) {
            ("linux", _)
            | ("freebsd", _)
            | ("dragonfly", _)
            | ("netbsd", _)
            | ("android", _)
            | ("haiku", _)
            | ("illumos", _)
            | ("openbsd", _)
            | ("emscripten", _)
            | ("hurd", _) => LibType::So,
            ("macos", _) | ("ios", _) | ("tvos", _) | ("visionos", _) => LibType::Dylib,
            ("windows", _) | ("cygwin", _) => LibType::Windows,
            _ => unimplemented!("The target {}-{} is not supported yet", os, env),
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

    fn links(&self, install_path_lib: &Path) {
        if self.with_main_ver != self.with_full_ver {
            let mut ln_sf = std::process::Command::new("ln");
            ln_sf.arg("-sf");
            ln_sf
                .arg(&self.with_full_ver)
                .arg(install_path_lib.join(&self.with_main_ver));
            let _ = ln_sf.status().unwrap();
        }

        let mut ln_sf = std::process::Command::new("ln");
        ln_sf.arg("-sf");
        ln_sf
            .arg(&self.with_full_ver)
            .arg(install_path_lib.join(&self.canonical));
        let _ = ln_sf.status().unwrap();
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
            self.links(install_path_lib);
        } else {
            copy(ws, shared_lib, install_path_lib.join(&self.canonical))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod unix_lib_names_tests {
    use super::*;
    use crate::build::LibraryCApiConfig;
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
}

pub fn cinstall(ws: &Workspace, packages: &[CPackage]) -> anyhow::Result<()> {
    // The stdlib is toolchain-wide: install each artifact once per destination.
    let mut stdlib_installs: HashSet<(PathBuf, PathBuf)> = HashSet::new();

    for pkg in packages {
        let paths = &pkg.install_paths;
        let capi_config = &pkg.capi_config;
        let build_targets = &pkg.build_targets;

        let destdir = &paths.destdir;

        let install_path_bin = append_to_destdir(destdir.as_deref(), &paths.bindir);
        let install_path_lib =
            append_to_destdir(destdir.as_deref(), &paths.lib_install_dir(capi_config));
        let install_path_pc = append_to_destdir(destdir.as_deref(), &paths.pkgconfigdir);
        let install_path_include = append_to_destdir(destdir.as_deref(), &paths.includedir);
        let install_path_data = append_to_destdir(destdir.as_deref(), &paths.datadir);

        create_dir_all(&install_path_lib)?;
        if !capi_config.library.plugin {
            create_dir_all(&install_path_pc)?;

            ws.gctx().shell().status("Installing", "pkg-config file")?;

            copy(
                ws,
                &build_targets.pc,
                install_path_pc.join(build_targets.pc.file_name().unwrap()),
            )?;
        }

        if capi_config.header.enabled {
            ws.gctx().shell().status("Installing", "header file")?;
            for (from, to) in build_targets.extra.include.iter() {
                let to = install_path_include.join(to);
                create_dir_all(to.parent().unwrap())?;
                copy(ws, from, to)?;
            }
        }

        if !build_targets.extra.data.is_empty() {
            ws.gctx().shell().status("Installing", "data file")?;
            for (from, to) in build_targets.extra.data.iter() {
                let to = install_path_data.join(to);
                create_dir_all(to.parent().unwrap())?;
                copy(ws, from, to)?;
            }
        }

        if let Some(cmake) = capi_config
            .cmake
            .as_ref()
            .filter(|_| !capi_config.library.plugin)
        {
            ws.gctx()
                .shell()
                .status("Installing", "CMake package files")?;
            // Built next to the pkg-config file.
            let built = build_targets.pc.parent().unwrap();
            let install_path_cmake = append_to_destdir(
                destdir.as_deref(),
                &cmake_config_gen::install_dir(&paths.libdir, &cmake.name),
            );
            create_dir_all(&install_path_cmake)?;
            for file in [
                cmake_config_gen::config_file_name(&cmake.name),
                cmake_config_gen::version_file_name(&cmake.name),
            ] {
                copy(ws, built.join(&file), install_path_cmake.join(&file))?;
            }
        }

        if let Some(ref static_lib) = build_targets.static_lib {
            if !capi_config.library.plugin {
                ws.gctx().shell().status("Installing", "static library")?;
                let file_name = build_targets.static_output_file_name().unwrap();

                copy(ws, static_lib, install_path_lib.join(file_name))?;
            }
        }

        if let Some(ref shared_lib) = build_targets.shared_lib {
            ws.gctx().shell().status("Installing", "shared library")?;

            let lib_type = LibType::from_build_targets(build_targets);
            match lib_type {
                LibType::So | LibType::Dylib => {
                    let lib = UnixLibNames::new(lib_type, &capi_config.library).unwrap();
                    lib.install(ws, capi_config, shared_lib, &install_path_lib)?;
                }
                LibType::Windows => {
                    let lib_name = build_targets.shared_output_file_name().unwrap();

                    if capi_config.library.install_subdir.is_none() {
                        let install_path_bin = append_to_destdir(destdir.as_deref(), &paths.bindir);
                        create_dir_all(&install_path_bin)?;

                        copy(ws, shared_lib, install_path_bin.join(lib_name))?;
                    } else {
                        // We assume they are plugins, install them in the custom libdir path
                        copy(ws, shared_lib, install_path_lib.join(lib_name))?;
                    }
                    if capi_config.library.import_library {
                        let impl_lib = build_targets.impl_lib.as_ref().unwrap();
                        let impl_lib_name = impl_lib.file_name().unwrap();
                        copy(ws, impl_lib, install_path_lib.join(impl_lib_name))?;
                        let def = build_targets.def.as_ref().unwrap();
                        let def_name = def.file_name().unwrap();
                        copy(ws, def, install_path_lib.join(def_name))?;
                    }
                }
            }
        }

        if let Some(stdlib) = &pkg.dynamic_stdlib {
            // The import library belongs in `$PREFIX/lib`, not in the
            // `install_subdir`-adjusted directory used for plugin libraries.
            stdlib_installs.insert((
                stdlib.clone(),
                append_to_destdir(destdir.as_deref(), &paths.libdir)
                    .join(stdlib.file_name().unwrap()),
            ));
        }

        if let Some(dll) = &pkg.dynamic_stdlib_dll {
            stdlib_installs.insert((dll.clone(), install_path_bin.join(dll.file_name().unwrap())));
        }

        if let Some(pdb) = &pkg.dynamic_stdlib_pdb {
            stdlib_installs.insert((pdb.clone(), install_path_bin.join(pdb.file_name().unwrap())));
        }

        if let Some(ref debug_info) = build_targets.debug_info {
            if debug_info.exists() {
                ws.gctx()
                    .shell()
                    .status("Installing", "debugging information")?;

                let destination_path = if capi_config.library.install_subdir.is_none() {
                    build_targets
                        .debug_info_file_name(&install_path_bin, &install_path_lib)
                        .unwrap()
                } else {
                    // We assume they are plugins, install them in the custom libdir path
                    build_targets
                        .debug_info_file_name(&install_path_lib, &install_path_lib)
                        .unwrap()
                };

                create_dir_all(destination_path.parent().unwrap())?;
                if debug_info.is_dir() {
                    let files = debug_info.read_dir()?.collect::<Result<Vec<_>, _>>()?;
                    for f in files.iter() {
                        let src = f.path();
                        let file_name = src.strip_prefix(debug_info)?;
                        let dst = destination_path.join(file_name);
                        match std::fs::create_dir_all(
                            dst.parent().expect("Source path is not complete"),
                        ) {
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
            create_dir_all(to.parent().unwrap())?;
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
