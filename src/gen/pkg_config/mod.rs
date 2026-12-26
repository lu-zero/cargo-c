#![allow(dead_code)]

//! pkg-config metadata for installed and uninstalled library paths.

use std::path::PathBuf;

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

mod config;
mod render;
mod syntax;

pub(crate) use render::build_pc_files;
pub(crate) use syntax::strip_include_path;

#[cfg(test)]
mod test;
