pub mod build;
pub mod build_targets;
pub mod cli;
pub mod config;
pub mod gen;
pub mod install;
pub mod target;

pub use gen::{cmake as cmake_config_gen, pkg_config as pkg_config_gen};
