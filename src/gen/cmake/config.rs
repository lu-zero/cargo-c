use cargo::workspace::Workspace;
use cargo_util::paths::write;

use super::cmake_includedir;
use super::syntax::{link_libraries, module_specs, shell_words};
use super::{CMakeConfig, SharedLibrary, StaticLibrary};
use crate::build::{CApiConfig, CMakeCApiConfig};
use crate::build_targets::BuildTargets;
use crate::install::{InstallLayout, InstallPaths, LibType, UnixLibNames};
use crate::target;
use std::path::{Path, PathBuf};

/// `<libdir>/cmake/<name>`, one of the locations `find_package` searches.
pub fn install_dir(libdir: &Path, name: &str) -> PathBuf {
    libdir.join("cmake").join(name)
}

/// `find_package(<Name>)` looks for `<lowercase name>-config.cmake`.
pub fn config_file_name(name: &str) -> String {
    format!("{}-config.cmake", name.to_lowercase())
}

pub fn version_file_name(name: &str) -> String {
    format!("{}-config-version.cmake", name.to_lowercase())
}

/// The CMake package configuration of an installed package, from the same
/// install paths, file names and consumer flags as its pkg-config file.
pub(crate) fn cmake_config(
    cmake: &CMakeCApiConfig,
    capi_config: &CApiConfig,
    build_targets: &BuildTargets,
    paths: &InstallPaths,
    static_libs: &str,
    stdlib: Option<&Path>,
    rustc_target: &target::Target,
) -> anyhow::Result<CMakeConfig> {
    let library_dir = paths.lib_install_dir(capi_config);
    let versioning = capi_config.library.versioning;
    let lib_type = LibType::from_build_targets(build_targets).ok_or_else(|| {
        anyhow::anyhow!(
            "The target {}-{} is not supported yet",
            rustc_target.os,
            rustc_target.env
        )
    })?;
    let is_dylib = matches!(lib_type, LibType::Dylib);

    let shared = build_targets
        .shared_lib
        .as_ref()
        .and_then(|_| match lib_type {
            LibType::So | LibType::Dylib => {
                let names = UnixLibNames::new(lib_type, &capi_config.library)?;
                let linked = names.linked_file(versioning);
                let no_soname = matches!(rustc_target.os.as_str(), "none" | "emscripten");
                let soname = if is_dylib {
                    // The install name the linker records is a path in libdir.
                    Some(
                        library_dir
                            .join(linked)
                            .to_string_lossy()
                            .replace('\\', "/"),
                    )
                } else if no_soname {
                    None
                } else if rustc_target.os == "android" {
                    Some(names.linked_file(false).to_string())
                } else {
                    Some(linked.to_string())
                };
                Some(SharedLibrary::Unix {
                    // Without a SONAME, use the canonical installed name rather
                    // than making CMake derive one from a versioned filename.
                    file: names.installed_file(versioning && !no_soname).to_string(),
                    soname,
                })
            }
            LibType::Windows => {
                // Without an import library a DLL cannot be linked.
                if !capi_config.library.import_library {
                    return None;
                }
                let import_library = build_targets.impl_lib.as_ref()?.file_name()?;
                Some(SharedLibrary::Windows {
                    dll: build_targets
                        .shared_output_file_name()?
                        .to_string_lossy()
                        .into_owned(),
                    import_library: import_library.to_string_lossy().into_owned(),
                })
            }
        });

    let static_lib = build_targets
        .static_output_file_name()
        .map(|file| StaticLibrary {
            file: file.to_string_lossy().into_owned(),
            link_libraries: link_libraries(static_libs),
        });

    let includedir = capi_config.header.enabled.then(|| {
        cmake_includedir(
            &paths.includedir,
            &capi_config.header.subdirectory,
            capi_config.pkg_config.strip_include_path_components,
        )
    });

    let pointer_width = rustc_target.cfg.iter().find_map(|cfg| match cfg {
        cargo_platform::Cfg::KeyPair(key, value) if key.as_str() == "target_pointer_width" => {
            value.parse().ok()
        }
        _ => None,
    });

    let config = CMakeConfig {
        name: cmake.name.clone(),
        namespace: cmake.namespace.clone(),
        target: cmake.target.clone(),
        version: capi_config.pkg_config.version.clone(),
        prefix: paths.prefix.clone(),
        libdir: paths.libdir.clone(),
        // A DLL with an install_subdir is installed beside its import library.
        bindir: match InstallLayout::from_capi_config(capi_config) {
            InstallLayout::Subdir => library_dir.clone(),
            InstallLayout::Standard => paths.bindir.clone(),
        },
        library_dir,
        stdlib: stdlib
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned()),
        includedir,
        includedir_root: paths.includedir.clone(),
        // Passed whole, in pkg-config's shell syntax; refused here when that
        // syntax is broken (an unterminated quote), as pkg-config would.
        compile_flags: match capi_config.pkg_config.cflags.as_deref() {
            Some(flags) => {
                shell_words(flags)
                    .map_err(|error| anyhow::anyhow!("pkg_config.cflags: {error}"))?;
                Some(flags.to_owned())
            }
            None => None,
        },
        requires: module_specs(capi_config.pkg_config.requires.as_deref().unwrap_or(""))
            .map_err(|error| anyhow::anyhow!("pkg_config.requires: {error}"))?,
        requires_private: module_specs(
            capi_config
                .pkg_config
                .requires_private
                .as_deref()
                .unwrap_or(""),
        )
        .map_err(|error| anyhow::anyhow!("pkg_config.requires_private: {error}"))?,
        shared,
        static_lib,
        pointer_width,
    };
    config.validate().map_err(|error| anyhow::anyhow!(error))?;
    Ok(config)
}

pub(crate) fn build_cmake_files(
    ws: &Workspace,
    root_output: &Path,
    cmake: &CMakeConfig,
) -> anyhow::Result<()> {
    ws.gctx()
        .shell()
        .status("Building", "CMake package files")?;
    write(
        root_output.join(config_file_name(&cmake.name)),
        cmake.render_config(),
    )?;
    write(
        root_output.join(version_file_name(&cmake.name)),
        cmake.render_version(),
    )
}
