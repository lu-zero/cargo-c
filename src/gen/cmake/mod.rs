//! CMake package configuration files (`<name>-config.cmake` and
//! `<name>-config-version.cmake`), so that `find_package(<name>)` finds an
//! installed library and links it through an imported target.

use super::pkg_config::strip_include_path;
use std::path::{Path, PathBuf};

/// The shared library as installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedLibrary {
    /// ELF or Mach-O: the installed file and, when the linker records one,
    /// the name a consumer's binary refers to it by.
    Unix {
        file: String,
        soname: Option<String>,
    },
    /// A DLL in `bindir` with its import library in `libdir`.
    Windows { dll: String, import_library: String },
}

/// The static library as installed, with the native libraries it needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticLibrary {
    pub file: String,
    pub link_libraries: Vec<String>,
}

/// Everything the configuration files say about one installed package.
#[derive(Debug, Clone)]
pub struct CMakeConfig {
    pub name: String,
    pub namespace: String,
    pub target: String,
    pub version: String,
    pub prefix: PathBuf,
    /// `libdir`: the configuration files go to `<libdir>/cmake/<name>`.
    pub libdir: PathBuf,
    /// Where the libraries are installed: `libdir` or its `install_subdir`.
    pub library_dir: PathBuf,
    /// Where a DLL is installed.
    pub bindir: PathBuf,
    /// The Rust standard library deployed into `libdir` with
    /// `-C prefer-dynamic` (its file, or import library on Windows), which
    /// both libraries link against.
    pub stdlib: Option<String>,
    pub includedir: Option<PathBuf>,
    /// `includedir` of the pkg-config file, which `${includedir}` names.
    pub includedir_root: PathBuf,
    /// `pkg_config.cflags`, in pkg-config's shell syntax.
    pub compile_flags: Option<String>,
    /// `pkg_config.requires`: modules both libraries' consumers need.
    pub requires: Vec<String>,
    /// `pkg_config.requires_private`: modules the static library also needs.
    pub requires_private: Vec<String>,
    pub shared: Option<SharedLibrary>,
    pub static_lib: Option<StaticLibrary>,
    pub pointer_width: Option<u32>,
}

mod config;
mod render;
mod syntax;

pub(crate) use config::{build_cmake_files, cmake_config};
pub use config::{config_file_name, install_dir, version_file_name};
pub use syntax::{link_libraries, module_specs, shell_words};

pub(crate) fn cmake_includedir(
    includedir: &Path,
    subdirectory: &str,
    components: usize,
) -> PathBuf {
    // pkg-config walks the logical ${includedir} path, which has fewer
    // ancestors than the absolute installation path. If that logical walk
    // reaches its fallback, do not let the absolute walk produce a different
    // directory; otherwise retain the established absolute-path result.
    let logical = Path::new("${includedir}").join(subdirectory);
    if strip_include_path(&logical, components) == Path::new("/") {
        return PathBuf::from("/");
    }
    let dir = includedir.join(subdirectory);
    strip_include_path(&dir, components)
}

#[cfg(test)]
mod test;
