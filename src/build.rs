use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use cargo::compiler::{unit_graph::UnitDep, unit_graph::UnitGraph, Executor, Unit};
use cargo::context::WarningHandling;
use cargo::ops::{self, CompileFilter, CompileOptions, FilterRule, LibRule};
use cargo::util::command_prelude::{ArgMatches, ArgMatchesExt, ProfileChecking, UserIntent};
use cargo::util::interning::InternedString;
use cargo::util::log_message::LogMessage;
use cargo::util::BuildLogger;
use cargo::workspace::profiles::Profiles;
use cargo::workspace::{FeatureValue, Package, PackageId, Target, TargetKind, Workspace};
use cargo::{CliResult, GlobalContext};

use anyhow::Context as _;
use cargo_platform::Platform;
use cargo_util::paths::{copy, create_dir_all, open, read, read_bytes, write};
use implib::def::ModuleDef;
use implib::{Flavor, ImportLibrary, MachineType};
use semver::Version;

use crate::build_targets::BuildTargets;
use crate::gen::cmake::{build_cmake_files, cmake_config};
use crate::gen::pkg_config::{build_pc_files, PkgConfig};
use crate::install::InstallPaths;
use crate::target;

pub(crate) fn path_file_name<'a>(
    path: &'a Path,
    description: &str,
) -> anyhow::Result<&'a std::ffi::OsStr> {
    path.file_name()
        .ok_or_else(|| anyhow::anyhow!("{description} path `{}` has no file name", path.display()))
}

pub(crate) fn path_parent<'a>(path: &'a Path, description: &str) -> anyhow::Result<&'a Path> {
    path.parent().ok_or_else(|| {
        anyhow::anyhow!(
            "{description} path `{}` has no parent directory",
            path.display()
        )
    })
}

/// Build the C header
fn build_include_file(
    ws: &Workspace,
    name: &str,
    version: Option<&Version>,
    root_output: &Path,
    root_path: &Path,
) -> anyhow::Result<()> {
    ws.gctx()
        .shell()
        .status("Building", "header file using cbindgen")?;
    let mut header_name = PathBuf::from(name);
    header_name.set_extension("h");
    let include_path = root_output.join(header_name);
    let crate_path = root_path;

    // TODO: map the errors
    let mut config = cbindgen::Config::from_root_or_default(crate_path);
    if let Some(version) = version {
        let warning = config.autogen_warning.unwrap_or_default();
        let version_info = format!(
            "\n#define {0}_MAJOR {1}\n#define {0}_MINOR {2}\n#define {0}_PATCH {3}\n",
            name.to_uppercase().replace('-', "_"),
            version.major,
            version.minor,
            version.patch
        );
        config.autogen_warning = Some(warning + &version_info);
    }
    cbindgen::Builder::new()
        .with_crate(crate_path)
        .with_config(config)
        .generate()
        .unwrap()
        .write_to_file(include_path);

    Ok(())
}

/// Copy the pre-built C header from the asset directory to the root_dir
fn copy_prebuilt_include_file(
    ws: &Workspace,
    build_targets: &BuildTargets,
    root_output: &Path,
) -> anyhow::Result<()> {
    let mut shell = ws.gctx().shell();
    shell.status("Populating", "uninstalled header directory")?;
    for (from, to) in build_targets.extra.include.iter() {
        let to = root_output.join("include").join(to);
        create_dir_all(path_parent(&to, "header install destination")?)?;
        copy(from, to)?;
    }

    Ok(())
}

fn patch_target(
    pkg: &mut Package,
    library_types: LibraryTypes,
    capi_config: &CApiConfig,
) -> anyhow::Result<()> {
    use cargo::compiler::CrateType;

    let manifest = pkg.manifest_mut();
    let targets = manifest.targets_mut();

    let mut kinds = Vec::with_capacity(3);

    if library_types.rlib {
        kinds.push(CrateType::Rlib);
    }

    if library_types.staticlib {
        kinds.push(CrateType::Staticlib);
    }

    if library_types.cdylib {
        kinds.push(CrateType::Cdylib);
    }

    for target in targets.iter_mut().filter(|t| t.is_lib()) {
        target.set_kind(TargetKind::Lib(kinds.to_vec()));
        target.set_name(&capi_config.library.name);
    }

    Ok(())
}

/// Build def file for windows-msvc
fn build_def_file(
    ws: &Workspace,
    name: &str,
    target: &target::Target,
    targetdir: &Path,
) -> anyhow::Result<()> {
    if target.os == "windows" && target.env == "msvc" {
        ws.gctx().shell().status("Building", ".def file")?;

        // Parse the .dll as an object file
        let dll_path = targetdir.join(format!("{}.dll", name.replace('-', "_")));
        let dll_content = std::fs::read(&dll_path)?;
        let dll_file = object::File::parse(&*dll_content)?;

        // Create the .def output file
        let def_file = cargo_util::paths::create(targetdir.join(format!("{name}.def")))?;

        write_def_file(dll_file, def_file)?;
    }

    Ok(())
}

fn write_def_file<W: std::io::Write>(dll_file: object::File, mut def_file: W) -> anyhow::Result<W> {
    use object::read::Object;

    writeln!(def_file, "EXPORTS")?;

    for export in dll_file.exports()? {
        let export = export?;
        let name = match export.name() {
            object::read::NameOrOrdinal::Name(n) => n,
            object::read::NameOrOrdinal::Ordinal(o) => {
                anyhow::bail!("ordinal-only export {o} cannot be listed in a .def file")
            }
        };
        def_file.write_all(name)?;
        def_file.write_all(b"\n")?;
    }

    Ok(def_file)
}

/// Build import library for windows
fn build_implib_file(
    ws: &Workspace,
    build_targets: &BuildTargets,
    name: &str,
    target: &target::Target,
    targetdir: &Path,
) -> anyhow::Result<()> {
    if target.os == "windows" || target.os == "cygwin" {
        ws.gctx().shell().status("Building", "implib")?;

        let def_path = targetdir.join(format!("{name}.def"));
        let def_contents = cargo_util::paths::read(&def_path)?;

        let flavor = match target.env.as_str() {
            "msvc" => Flavor::Msvc,
            _ => Flavor::Gnu,
        };

        let machine_type = match target.arch.as_str() {
            "x86_64" => MachineType::AMD64,
            "x86" => MachineType::I386,
            "aarch64" => MachineType::ARM64,
            _ => {
                return Err(anyhow::anyhow!(
                    "Windows support for {} is not implemented yet.",
                    target.arch
                ))
            }
        };

        let lib_name = build_targets
            .shared_output_file_name()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot build import library for `{name}` without a shared library output"
                )
            })?
            .into_string()
            .map_err(|_| {
                anyhow::anyhow!("shared library output name for `{name}` is not valid UTF-8")
            })?;
        let implib_path = build_targets.impl_lib.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "cannot build import library for `{name}`: target has no import library output"
            )
        })?;

        let implib_file = cargo_util::paths::create(implib_path)?;
        write_implib(implib_file, lib_name, machine_type, flavor, &def_contents)?;
    }

    Ok(())
}

fn write_implib<W: std::io::Write + std::io::Seek>(
    mut w: W,
    lib_name: String,
    machine_type: MachineType,
    flavor: Flavor,
    def_contents: &str,
) -> anyhow::Result<W> {
    let mut module_def = ModuleDef::parse(def_contents, machine_type)?;
    module_def.import_name = lib_name;

    let import_library = ImportLibrary::from_def(module_def, machine_type, flavor);

    import_library.write_to(&mut w)?;

    Ok(w)
}

const CACHE_FORMAT: u32 = 1;

/// State of the cargo-c cache file for one package, resolved before compiling.
#[derive(Debug)]
enum CacheState {
    Valid {
        static_libs: String,
        out_dir: Option<PathBuf>,
    },
    Stale,
}

#[derive(Debug)]
struct FingerPrint {
    id: PackageId,
    root_output: PathBuf,
    build_targets: BuildTargets,
    install_paths: InstallPaths,
    /// Generated files that must exist for a cached build to be installable.
    auxiliary_outputs: Vec<PathBuf>,
    static_libs: String,
    /// Build-script output directory captured for this build, if any.
    out_dir: Option<PathBuf>,
    hasher: DefaultHasher,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Cache {
    hash: String,
    static_libs: String,
    #[serde(default)]
    format: u32,
    /// Relative to `root_output` when possible, absolute otherwise.
    #[serde(default)]
    out_dir: Option<PathBuf>,
}

impl FingerPrint {
    fn new(
        id: &PackageId,
        root_output: &Path,
        build_targets: &BuildTargets,
        install_paths: &InstallPaths,
        capi_config: &CApiConfig,
    ) -> Self {
        let mut hasher = DefaultHasher::new();

        capi_config.hash(&mut hasher);

        let mut auxiliary_outputs = vec![
            build_targets.pc.clone(),
            root_output.join(format!(
                "{}-uninstalled.pc",
                capi_config.pkg_config.filename
            )),
        ];
        if let Some(cmake) = capi_config.enabled_cmake_config() {
            auxiliary_outputs
                .push(root_output.join(crate::gen::cmake::config_file_name(&cmake.name)));
            auxiliary_outputs
                .push(root_output.join(crate::gen::cmake::version_file_name(&cmake.name)));
        }
        // BuildTargets declares these on Windows even when generation and
        // installation are disabled. Hash them only when they must exist.
        if build_targets.shared_lib.is_some() && capi_config.library.import_library {
            auxiliary_outputs.extend(build_targets.def.iter().cloned());
            auxiliary_outputs.extend(build_targets.impl_lib.iter().cloned());
        }

        Self {
            id: id.to_owned(),
            root_output: root_output.to_owned(),
            build_targets: build_targets.clone(),
            install_paths: install_paths.clone(),
            auxiliary_outputs,
            static_libs: String::new(),
            out_dir: None,
            hasher,
        }
    }

    fn hash(&self) -> anyhow::Result<Option<String>> {
        let mut hasher = self.hasher.clone();
        self.install_paths.hash(&mut hasher);

        let mut paths: Vec<&PathBuf> = Vec::new();
        if let Some(include) = &self.build_targets.include {
            paths.push(include);
        }
        paths.extend(&self.build_targets.static_lib);
        paths.extend(&self.build_targets.shared_lib);
        paths.extend(&self.auxiliary_outputs);

        for path in paths.iter() {
            if let Ok(buf) = read_bytes(path) {
                hasher.write(&buf);
            } else {
                return Ok(None);
            };
        }

        let hash = hasher.finish();
        // the hash is stored in a toml file which does not support u64 so store
        // it as a string to prevent overflows.
        Ok(Some(hash.to_string()))
    }

    fn path(&self) -> PathBuf {
        // Use the crate name in the cache file as the same target dir
        // may be used to build various libs
        self.root_output
            .join(format!("cargo-c-{}.cache", self.id.name()))
    }

    fn load_previous(&self) -> anyhow::Result<Cache> {
        let mut f = open(self.path())?;
        let mut cache_str = String::new();
        f.read_to_string(&mut cache_str)?;
        let cache = toml::from_str(&cache_str)?;

        Ok(cache)
    }

    /// Resolve the on-disk cache into an explicit state before compilation.
    fn state(&self) -> CacheState {
        match (self.load_previous(), self.hash()) {
            (Ok(prev), Ok(Some(current)))
                if prev.hash == current && prev.format == CACHE_FORMAT =>
            {
                let out_dir = prev.out_dir.map(|path| self.root_output.join(path));
                if out_dir.as_ref().is_some_and(|path| !path.is_dir()) {
                    CacheState::Stale
                } else {
                    CacheState::Valid {
                        static_libs: prev.static_libs,
                        out_dir,
                    }
                }
            }
            _ => CacheState::Stale,
        }
    }

    fn store(&self) -> anyhow::Result<()> {
        if let Some(hash) = self.hash()? {
            let out_dir = self.out_dir.as_ref().map(|path| {
                path.strip_prefix(&self.root_output)
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|_| path.clone())
            });
            let cache = Cache {
                hash,
                static_libs: self.static_libs.to_owned(),
                format: CACHE_FORMAT,
                out_dir,
            };
            let buf = toml::to_string(&cache)?;
            write(self.path(), buf)?;
        }

        Ok(())
    }
}

#[derive(Debug, Hash)]
pub struct CApiConfig {
    pub header: HeaderCApiConfig,
    pub pkg_config: PkgConfigCApiConfig,
    pub library: LibraryCApiConfig,
    pub install: InstallCApiConfig,
    pub cmake: Option<CMakeCApiConfig>,
}

impl CApiConfig {
    /// The CMake package to emit, or `None` when disabled or building a plugin.
    pub(crate) fn enabled_cmake_config(&self) -> Option<&CMakeCApiConfig> {
        self.cmake.as_ref().filter(|_| !self.library.plugin)
    }
}

/// `[package.metadata.capi.cmake]`: the package and target names of the
/// generated CMake package configuration.
#[derive(Debug, Hash)]
pub struct CMakeCApiConfig {
    pub name: String,
    pub namespace: String,
    pub target: String,
}

#[derive(Debug, Hash)]
pub struct HeaderCApiConfig {
    pub name: String,
    pub subdirectory: String,
    pub generation: bool,
    pub enabled: bool,
    pub emit_version_constants: bool,
}

#[derive(Debug, Hash)]
pub struct PkgConfigCApiConfig {
    pub name: String,
    pub filename: String,
    pub description: String,
    pub version: String,
    pub requires: Option<String>,
    pub requires_private: Option<String>,
    pub cflags: Option<String>,
    pub strip_include_path_components: usize,
}

#[derive(Debug, Hash)]
pub enum VersionSuffix {
    Major,
    MajorMinor,
    MajorMinorPatch,
}

#[derive(Debug, Hash)]
pub struct LibraryCApiConfig {
    pub name: String,
    pub version: Version,
    pub install_subdir: Option<String>,
    pub versioning: bool,
    pub version_suffix_components: Option<VersionSuffix>,
    pub import_library: bool,
    pub rustflags: Vec<String>,
    /// dlopen plugin module: unprefixed name, no SONAME versioning,
    /// `install_subdir` required. Refuses unprefixed/versioned installs into
    /// the default libdir. Distinct from a C library that merely uses
    /// `install_subdir` as a plugin directory (e.g. GStreamer).
    pub plugin: bool,
}

impl LibraryCApiConfig {
    /// `libfoo` or `foo`, for soname / install basename without extension.
    pub fn unix_basename(&self) -> String {
        if self.plugin {
            self.name.clone()
        } else {
            format!("lib{}", self.name)
        }
    }

    pub fn sover(&self) -> String {
        let major = self.version.major;
        let minor = self.version.minor;
        let patch = self.version.patch;

        match self.version_suffix_components {
            None => match (major, minor, patch) {
                (0, 0, patch) => format!("0.0.{patch}"),
                (0, minor, _) => format!("0.{minor}"),
                (major, _, _) => format!("{major}"),
            },
            Some(VersionSuffix::Major) => format!("{major}"),
            Some(VersionSuffix::MajorMinor) => format!("{major}.{minor}"),
            Some(VersionSuffix::MajorMinorPatch) => format!("{major}.{minor}.{patch}"),
        }
    }
}

/// Plugin modules are dlopened, not linked with `-lfoo`. The installed
/// basename is unprefixed, so they must not land in the default libdir and
/// must not grow SONAME versioning.
pub(crate) fn validate_plugin_mode(
    plugin: bool,
    install_subdir: Option<&str>,
    versioning_explicitly_true: bool,
) -> anyhow::Result<()> {
    if !plugin {
        return Ok(());
    }
    if !install_subdir.is_some_and(|s| !s.is_empty()) {
        anyhow::bail!(
            "`plugin = true` requires a non-empty `install_subdir` \
             (unprefixed libraries must not be installed into the default libdir)"
        );
    }
    if versioning_explicitly_true {
        anyhow::bail!(
            "`plugin = true` cannot be combined with `versioning = true` \
             (versioned unprefixed names are a footgun)"
        );
    }
    Ok(())
}

#[derive(Debug, Default, Hash)]
pub struct InstallCApiConfig {
    pub include: Vec<InstallTarget>,
    pub data: Vec<InstallTarget>,
}

#[derive(Debug, Hash)]
pub enum InstallTarget {
    Asset(InstallTargetPaths),
    Generated(InstallTargetPaths),
}

#[derive(Clone, Debug, Hash)]
pub struct InstallTargetPaths {
    /// pattern to feed to glob::glob()
    ///
    /// if the InstallTarget is Asset its root is the the root_path
    /// if the InstallTarget is Generated its root is the root_output
    pub from: String,
    /// The path to be joined to the canonical directory to install the files discovered by the
    /// glob, e.g. `{includedir}/{to}` for includes.
    pub to: String,
}

impl InstallTargetPaths {
    pub fn from_value(value: &toml::value::Value, default_to: &str) -> anyhow::Result<Self> {
        let from = value
            .get("from")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("a from field is required"))?;
        let to = value
            .get("to")
            .and_then(|v| v.as_str())
            .unwrap_or(default_to);

        Ok(InstallTargetPaths {
            from: from.to_string(),
            to: to.to_string(),
        })
    }

    pub fn install_paths(
        &self,
        root: &Path,
    ) -> anyhow::Result<impl Iterator<Item = (PathBuf, PathBuf)>> {
        let pattern = root.join(&self.from);
        let base_pattern = if self.from.contains("/**") {
            pattern
                .iter()
                .take_while(|&c| c != std::ffi::OsStr::new("**"))
                .collect()
        } else {
            pattern.parent().unwrap().to_path_buf()
        };
        let pattern = pattern.to_str().unwrap();
        let to = PathBuf::from(&self.to);
        let g = glob::glob(pattern)?.filter_map(move |p| {
            if let Ok(p) = p {
                if p.is_file() {
                    let from = p;
                    let to = to.join(from.strip_prefix(&base_pattern).unwrap());
                    Some((from, to))
                } else {
                    None
                }
            } else {
                None
            }
        });

        Ok(g)
    }
}

fn make_rustflags_args(args: &str) -> impl Iterator<Item = String> + use<'_> {
    args.split(' ')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Resolve `[package.metadata.capi.library]` with explicit precedence:
/// `plugin = true` (validated against the *declared* `versioning`) and
/// `target.os == "android"` both force `versioning = false`; `plugin` also
/// forces `import_library = false`. Header disabling is handled by
/// `apply_plugin_header_policy` when composing the manifest configuration.
fn resolve_library_config(
    name: &str,
    default_version: &Version,
    rustc_target: &target::Target,
    capi: Option<&toml::Value>,
) -> anyhow::Result<LibraryCApiConfig> {
    let library = capi.and_then(|v| v.get("library"));
    let mut lib_name = String::from(name);
    let mut version = default_version.clone();
    let mut install_subdir = None;
    let mut versioning = true;
    let mut versioning_explicitly_true = false;
    let mut version_suffix_components = None;
    let mut import_library = true;
    let mut rustflags = Vec::new();
    let mut plugin = false;

    if let Some(library) = library {
        let library = library
            .as_table()
            .context("`package.metadata.capi.library` must be a table")?;
        let string = |key: &str| {
            library
                .get(key)
                .map(|value| {
                    value.as_str().with_context(|| {
                        format!("`package.metadata.capi.library.{key}` must be a string")
                    })
                })
                .transpose()
        };
        let boolean = |key: &str| {
            library
                .get(key)
                .map(|value| {
                    value.as_bool().with_context(|| {
                        format!("`package.metadata.capi.library.{key}` must be a boolean")
                    })
                })
                .transpose()
        };
        if let Some(override_name) = string("name")? {
            lib_name = String::from(override_name);
        }
        if let Some(override_version) = string("version")? {
            version = Version::parse(override_version)
                .context("Invalid `package.metadata.capi.library.version`")?;
        }
        install_subdir = string("install_subdir")?.map(String::from);
        let declared_versioning = boolean("versioning")?;
        versioning = declared_versioning.unwrap_or(true);
        versioning_explicitly_true = declared_versioning == Some(true);

        if let Some(value) = library.get("version_suffix_components") {
            let value = value.as_integer().with_context(|| {
                format!("Value for `version_suffix_components` is not an integer: {value:?}")
            })?;
            version_suffix_components = Some(match value {
                1 => VersionSuffix::Major,
                2 => VersionSuffix::MajorMinor,
                3 => VersionSuffix::MajorMinorPatch,
                _ => anyhow::bail!("Out of range value for version suffix components: {value}"),
            });
        }

        import_library = boolean("import_library")?.unwrap_or(true);
        plugin = boolean("plugin")?.unwrap_or(false);

        if let Some(args) = string("rustflags")? {
            rustflags.extend(make_rustflags_args(args));
        }

        if let Some(targets) = library.get("target") {
            let targets = targets
                .as_table()
                .context("`package.metadata.capi.library.target` must be a table")?;
            for (key, settings) in targets {
                let platform = Platform::from_str(key).with_context(|| {
                    format!("Invalid `package.metadata.capi.library.target.{key}`")
                })?;
                let settings = settings.as_table().with_context(|| {
                    format!("`package.metadata.capi.library.target.{key}` must be a table")
                })?;
                if let Some(flags) = settings.get("rustflags") {
                    let flags = flags.as_str().with_context(|| {
                        format!("`package.metadata.capi.library.target.{key}.rustflags` must be a string")
                    })?;
                    if platform.matches(name, &rustc_target.cfg) {
                        rustflags.extend(make_rustflags_args(flags));
                    }
                }
            }
        }
    }

    if rustc_target.os == "android" {
        versioning = false;
    }

    // Validate against the declared value captured before target/plugin forcing.
    validate_plugin_mode(
        plugin,
        install_subdir.as_deref(),
        versioning_explicitly_true,
    )?;
    if plugin {
        versioning = false;
        import_library = false;
    }

    Ok(LibraryCApiConfig {
        name: lib_name,
        version,
        install_subdir,
        versioning,
        version_suffix_components,
        import_library,
        rustflags,
        plugin,
    })
}

struct ParsedHeaderConfig {
    header: HeaderCApiConfig,
    enabled_explicit: bool,
}

/// Parse header defaults and overrides without applying plugin policy.
fn parse_header_config(
    name: &str,
    capi: Option<&toml::Value>,
) -> anyhow::Result<ParsedHeaderConfig> {
    let header = capi.and_then(|v| v.get("header"));
    let enabled_explicit = header.and_then(|h| h.get("enabled")).is_some();

    let subdirectory = header
        .as_ref()
        .and_then(|h| h.get("subdirectory"))
        .map(|v| {
            if let Ok(b) = v.clone().try_into::<bool>() {
                Ok(if b {
                    String::from(name)
                } else {
                    String::from("")
                })
            } else {
                v.clone().try_into::<String>()
            }
        })
        .unwrap_or_else(|| Ok(String::from(name)))?;

    let config = if let Some(capi) = capi {
        HeaderCApiConfig {
            name: header
                .as_ref()
                .and_then(|h| h.get("name"))
                .or_else(|| capi.get("header_name"))
                .map(|v| v.clone().try_into())
                .unwrap_or_else(|| Ok(String::from(name)))?,
            subdirectory,
            generation: header
                .as_ref()
                .and_then(|h| h.get("generation"))
                .map(|v| v.clone().try_into())
                .unwrap_or(Ok(true))?,
            enabled: header
                .as_ref()
                .and_then(|h| h.get("enabled"))
                .map(|v| v.clone().try_into())
                .unwrap_or(Ok(true))?,
            emit_version_constants: header
                .as_ref()
                .and_then(|h| h.get("emit_version_constants"))
                .map(|v| v.clone().try_into())
                .unwrap_or(Ok(true))?,
        }
    } else {
        HeaderCApiConfig {
            name: String::from(name),
            subdirectory: String::from(name),
            generation: true,
            enabled: true,
            emit_version_constants: true,
        }
    };

    Ok(ParsedHeaderConfig {
        header: config,
        enabled_explicit,
    })
}

/// Apply plugin module policy to an already parsed header configuration.
fn apply_plugin_header_policy(config: &mut HeaderCApiConfig, enabled_explicit: bool, plugin: bool) {
    if plugin && !enabled_explicit {
        config.enabled = false;
    }
}

fn resolve_pkg_config_config(
    name: &str,
    pkg: &Package,
    capi: Option<&toml::Value>,
) -> anyhow::Result<PkgConfigCApiConfig> {
    let pc = capi.and_then(|v| v.get("pkg_config"));
    let mut pc_name = String::from(name);
    let mut pc_filename = String::from(name);
    let mut description = String::from(
        pkg.manifest()
            .metadata()
            .description
            .as_deref()
            .unwrap_or(""),
    );
    let mut version = pkg.version().to_string();
    let mut requires = None;
    let mut requires_private = None;
    let mut cflags = None;
    let mut strip_include_path_components = 0;

    if let Some(pc) = pc {
        if let Some(override_name) = pc.get("name").and_then(|v| v.as_str()) {
            pc_name = String::from(override_name);
        }
        if let Some(override_filename) = pc.get("filename").and_then(|v| v.as_str()) {
            pc_filename = String::from(override_filename);
        }
        if let Some(override_description) = pc.get("description").and_then(|v| v.as_str()) {
            description = String::from(override_description);
        }
        if let Some(override_version) = pc.get("version").and_then(|v| v.as_str()) {
            version = String::from(override_version);
        }
        if let Some(req) = pc.get("requires").and_then(|v| v.as_str()) {
            requires = Some(String::from(req));
        }
        if let Some(req) = pc.get("requires_private").and_then(|v| v.as_str()) {
            requires_private = Some(String::from(req));
        }
        if let Some(flags) = pc.get("cflags").and_then(|v| v.as_str()) {
            cflags = Some(String::from(flags));
        }
        strip_include_path_components = pc
            .get("strip_include_path_components")
            .map(|v| v.clone().try_into())
            .unwrap_or_else(|| Ok(0))?
    }

    Ok(PkgConfigCApiConfig {
        name: pc_name,
        filename: pc_filename,
        description,
        version,
        requires,
        requires_private,
        cflags,
        strip_include_path_components,
    })
}

fn custom_install_target_paths(
    root: &toml::Value,
    subdirectory: &str,
    targets: &mut Vec<InstallTarget>,
) -> anyhow::Result<()> {
    if let Some(assets) = root.get("asset").and_then(|v| v.as_array()) {
        for asset in assets {
            let target_paths = InstallTargetPaths::from_value(asset, subdirectory)?;
            targets.push(InstallTarget::Asset(target_paths));
        }
    }

    if let Some(generated) = root.get("generated").and_then(|v| v.as_array()) {
        for gen in generated {
            let target_paths = InstallTargetPaths::from_value(gen, subdirectory)?;
            targets.push(InstallTarget::Generated(target_paths));
        }
    }

    Ok(())
}

fn resolve_install_config(
    name: &str,
    header: &HeaderCApiConfig,
    capi: Option<&toml::Value>,
) -> anyhow::Result<InstallCApiConfig> {
    let default_assets_include = InstallTargetPaths {
        from: "assets/capi/include/**/*".to_string(),
        to: header.subdirectory.clone(),
    };

    let header_name = if header.name.ends_with(".h") {
        format!("assets/{}", header.name)
    } else {
        format!("assets/{}.h", header.name)
    };

    let default_legacy_asset_include = InstallTargetPaths {
        from: header_name,
        to: header.subdirectory.clone(),
    };

    let default_generated_include = InstallTargetPaths {
        from: "capi/include/**/*".to_string(),
        to: header.subdirectory.clone(),
    };

    let mut include_targets = vec![
        InstallTarget::Asset(default_assets_include),
        InstallTarget::Asset(default_legacy_asset_include),
        InstallTarget::Generated(default_generated_include),
    ];
    let mut data_targets = Vec::new();
    let mut data_subdirectory = String::from(name);

    let install = capi.and_then(|v| v.get("install"));
    if let Some(install) = install {
        if let Some(includes) = install.get("include") {
            custom_install_target_paths(includes, &header.subdirectory, &mut include_targets)?;
        }
        if let Some(data) = install.get("data") {
            if let Some(subdir) = data.get("subdirectory").and_then(|v| v.as_str()) {
                data_subdirectory = String::from(subdir);
            }
            custom_install_target_paths(data, &data_subdirectory, &mut data_targets)?;
        }
    }

    let default_assets_data = InstallTargetPaths {
        from: "assets/capi/share/**/*".to_string(),
        to: data_subdirectory.clone(),
    };

    let default_generated_data = InstallTargetPaths {
        from: "capi/share/**/*".to_string(),
        to: data_subdirectory,
    };

    data_targets.extend([
        InstallTarget::Asset(default_assets_data),
        InstallTarget::Generated(default_generated_data),
    ]);

    Ok(InstallCApiConfig {
        include: include_targets,
        data: data_targets,
    })
}

fn valid_cmake_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'+'))
}

fn validate_cmake_name(name: &str) -> anyhow::Result<()> {
    if name == "." || name == ".." || !valid_cmake_segment(name) {
        anyhow::bail!(
            "Value for `cmake.name` must be a non-empty single path component containing only ASCII alphanumerics, `_`, `-`, `.` or `+`: {name:?}"
        );
    }
    Ok(())
}

fn validate_cmake_target(value: &str, key: &str) -> anyhow::Result<()> {
    if value
        .split("::")
        .any(|segment| segment == "." || segment == ".." || !valid_cmake_segment(segment))
    {
        anyhow::bail!(
            "Value for `cmake.{key}` must contain non-empty `::`-separated segments containing only ASCII alphanumerics, `_`, `-`, `.` or `+`: {value:?}"
        );
    }
    Ok(())
}

fn resolve_cmake_config(
    cmake: Option<&toml::Value>,
    pkg_config: &PkgConfigCApiConfig,
    library: &LibraryCApiConfig,
) -> anyhow::Result<Option<CMakeCApiConfig>> {
    let Some(cmake) = cmake else {
        return Ok(None);
    };
    let table = cmake
        .as_table()
        .with_context(|| format!("Value for `cmake` is not a table: {cmake:?}"))?;
    let field = |key: &str| -> anyhow::Result<Option<String>> {
        table
            .get(key)
            .map(|v| {
                v.as_str()
                    .map(String::from)
                    .with_context(|| format!("Value for `cmake.{key}` is not a string: {v:?}"))
            })
            .transpose()
    };
    let name = field("name")?.unwrap_or_else(|| pkg_config.filename.clone());
    let namespace = field("namespace")?.unwrap_or_else(|| name.clone());
    let target = field("target")?.unwrap_or_else(|| library.name.clone());
    validate_cmake_name(&name)?;
    validate_cmake_target(&namespace, "namespace")?;
    validate_cmake_target(&target, "target")?;
    Ok(Some(CMakeCApiConfig {
        name,
        namespace,
        target,
    }))
}

fn load_manifest_capi_config(
    pkg: &Package,
    rustc_target: &target::Target,
) -> anyhow::Result<CApiConfig> {
    let name = &pkg
        .manifest()
        .targets()
        .iter()
        .find(|t| t.is_lib())
        .unwrap()
        .crate_name();
    let root_path = pkg.root().to_path_buf();
    let manifest_str = read(&root_path.join("Cargo.toml"))?;
    let toml = manifest_str.parse::<toml::Table>()?;

    let capi = toml
        .get("package")
        .and_then(|v| v.get("metadata"))
        .and_then(|v| v.get("capi"));

    if let Some(min_version) = capi
        .as_ref()
        .and_then(|capi| capi.get("min_version"))
        .and_then(|v| v.as_str())
    {
        let min_version = Version::parse(min_version)?;
        let version = Version::parse(env!("CARGO_PKG_VERSION"))?;
        if min_version > version {
            anyhow::bail!(
                "Minimum required cargo-c version is {} but using cargo-c version {}",
                min_version,
                version
            );
        }
    }

    // Keep the historical error precedence: header, pkg-config, library, then install.
    let ParsedHeaderConfig {
        mut header,
        enabled_explicit,
    } = parse_header_config(name, capi)?;
    let pkg_config = resolve_pkg_config_config(name, pkg, capi)?;
    let library = resolve_library_config(name, pkg.version(), rustc_target, capi)?;
    apply_plugin_header_policy(&mut header, enabled_explicit, library.plugin);
    let install = resolve_install_config(name, &header, capi)?;

    let cmake = resolve_cmake_config(capi.and_then(|v| v.get("cmake")), &pkg_config, &library)?;

    Ok(CApiConfig {
        header,
        pkg_config,
        library,
        install,
        cmake,
    })
}

fn compile_options(
    ws: &Workspace,
    gctx: &GlobalContext,
    args: &ArgMatches,
    profile: InternedString,
    compile_intent: UserIntent,
) -> anyhow::Result<CompileOptions> {
    use cargo::compiler::CompileKind;
    let mut compile_opts =
        args.compile_options(gctx, compile_intent, Some(ws), ProfileChecking::Custom)?;

    compile_opts.build_config.requested_profile = profile;

    std::rc::Rc::get_mut(&mut compile_opts.cli_features.features)
        .unwrap()
        .insert(FeatureValue::new("capi".into()));

    compile_opts.filter = CompileFilter::new(
        LibRule::True,
        FilterRule::none(),
        FilterRule::none(),
        FilterRule::none(),
        FilterRule::none(),
    );

    // Preserve non-compiling outcomes so callers can skip post-build steps.
    compile_opts.build_config.unit_graph = args.flag("unit-graph");
    compile_opts.build_config.dry_run = args.flag("dry-run");

    let rustc = gctx.load_global_rustc(Some(ws))?;

    // Always set the target, requested_kinds is a vec of a single element.
    if compile_opts.build_config.requested_kinds[0].is_host() {
        compile_opts.build_config.requested_kinds =
            CompileKind::from_requested_targets(gctx, &[rustc.host.to_string()])?
    }

    Ok(compile_opts)
}

/// Facts gathered while compiling, handed to the post-build phase once.
#[derive(Debug, Default)]
struct BuildOutputs {
    rebuilt: HashSet<PackageId>,
    link_line: HashMap<PackageId, String>,
    out_dirs: HashMap<PackageId, PathBuf>,
}

/// Resolved post-build freshness for one package. A stale cache without a
/// rebuild remains an error in `for_package`, not a usable output state.
#[derive(Debug)]
enum PackageFreshness {
    Rebuilt {
        pkg_config_static_libs: String,
        static_libs: String,
    },
    Reused {
        static_libs: String,
    },
}

impl PackageFreshness {
    fn rebuilt(&self) -> bool {
        matches!(self, Self::Rebuilt { .. })
    }

    fn pkg_config_static_libs(&self) -> &str {
        match self {
            Self::Rebuilt {
                pkg_config_static_libs,
                ..
            } => pkg_config_static_libs,
            Self::Reused { .. } => "",
        }
    }

    fn static_libs(&self) -> &str {
        match self {
            Self::Rebuilt { static_libs, .. } | Self::Reused { static_libs } => static_libs,
        }
    }
}

impl BuildOutputs {
    fn for_package(
        &self,
        id: &PackageId,
        cache_state: &CacheState,
        library_types: LibraryTypes,
        rustc_target: &target::Target,
    ) -> anyhow::Result<PackageFreshness> {
        if self.rebuilt.contains(id) {
            let (pkg_config_static_libs, static_libs) = if library_types.only_cdylib() {
                (String::new(), String::new())
            } else if let Some(libs) = self.link_line.get(id) {
                (static_libraries(libs, rustc_target), libs.clone())
            } else {
                (String::new(), String::new())
            };
            Ok(PackageFreshness::Rebuilt {
                pkg_config_static_libs,
                static_libs,
            })
        } else {
            match cache_state {
                CacheState::Valid { static_libs, .. } => Ok(PackageFreshness::Reused {
                    static_libs: static_libs.clone(),
                }),
                CacheState::Stale => anyhow::bail!(
                    "cache for package {} is stale but cargo did not rebuild it",
                    id.name()
                ),
            }
        }
    }
}

/// The compile phase either emitted a graph/dry-run without invoking rustc,
/// or ran rustc and produced outputs for the post-build phase.
#[derive(Debug)]
enum CompileOutcome {
    UnitGraph,
    DryRun,
    Compiled(BuildOutputs),
}

#[derive(Default)]
struct Exec {
    rebuilt: Mutex<HashSet<PackageId>>,
    link_line: Mutex<HashMap<PackageId, String>>,
    out_dirs: Mutex<HashMap<PackageId, PathBuf>>,
}

impl Exec {
    fn outputs(&self, out_dirs: HashMap<PackageId, PathBuf>) -> BuildOutputs {
        let mut captured_out_dirs = self.out_dirs.lock().unwrap().clone();
        captured_out_dirs.extend(out_dirs);
        BuildOutputs {
            rebuilt: self.rebuilt.lock().unwrap().clone(),
            link_line: self.link_line.lock().unwrap().clone(),
            out_dirs: captured_out_dirs,
        }
    }
}

use cargo::CargoResult;
use cargo_util::{ExecStats, ProcessBuilder};

impl Executor for Exec {
    fn exec(
        &self,
        cmd: &ProcessBuilder,
        id: PackageId,
        target: &Target,
        mode: CompileMode,
        on_stdout_line: &mut dyn FnMut(&str) -> CargoResult<()>,
        on_stderr_line: &mut dyn FnMut(&str) -> CargoResult<()>,
        capture_rusage: bool,
    ) -> (ExecStats, CargoResult<()>) {
        if mode == CompileMode::Build && target.is_lib() {
            self.rebuilt.lock().unwrap().insert(id);
            if let Some(out_dir) = cmd
                .get_envs()
                .get("OUT_DIR")
                .and_then(|value| value.as_ref())
            {
                self.out_dirs
                    .lock()
                    .unwrap()
                    .insert(id, PathBuf::from(out_dir));
            }
        }
        let (stats, result) = cmd.exec_with_streaming(
            on_stdout_line,
            &mut |s| {
                #[derive(serde::Deserialize, Debug)]
                struct Message {
                    message: String,
                    level: String,
                }

                if let Ok(msg) = serde_json::from_str::<Message>(s) {
                    // suppress the native-static-libs messages
                    if msg.level == "note" {
                        if msg.message.starts_with("Link against the following native artifacts when linking against this static library") {
                            Ok(())
                        } else if let Some(link_line) = msg.message.strip_prefix("native-static-libs:") {
                            self.link_line.lock().unwrap().insert(id, link_line.to_string());
                            Ok(())
                        } else {
                            on_stderr_line(s)
                        }
                    } else {
                        on_stderr_line(s)
                    }
                } else {
                    on_stderr_line(s)
                }
            },
            false,
            capture_rusage,
        );
        (stats, result.map(drop))
    }
}

use cargo::compiler::{unit_graph, CompileMode, UnitInterner};
use cargo::ops::create_bcx;
// `bcx.extra_compiler_args` is an FxHashMap, not a std HashMap.
use cargo::util::data_structures::HashMap as CargoHashMap;

fn set_deps_args(
    dep: &UnitDep,
    graph: &UnitGraph,
    extra_compiler_args: &mut CargoHashMap<Unit, Vec<String>>,
    global_args: &[String],
) {
    if !dep.unit_for.is_for_host() {
        for dep in graph[&dep.unit].iter() {
            set_deps_args(dep, graph, extra_compiler_args, global_args);
        }
        extra_compiler_args
            .entry(dep.unit.clone())
            .or_insert_with(|| global_args.to_owned());
    }
}

fn build_logger(ws: &Workspace<'_>, options: &CompileOptions) -> CargoResult<Option<BuildLogger>> {
    let logger = BuildLogger::maybe_new(ws, &options.build_config)?;

    if let Some(ref logger) = logger {
        let rustc = ws.gctx().load_global_rustc(Some(ws))?;
        let num_cpus = std::thread::available_parallelism()
            .ok()
            .map(|x| x.get() as u64);
        logger.log(LogMessage::BuildStarted {
            command: std::env::args_os()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect(),
            cwd: ws.gctx().cwd().to_path_buf(),
            host: rustc.host.to_string(),
            jobs: options.build_config.jobs,
            num_cpus,
            profile: options.build_config.requested_profile.to_string(),
            rustc_version: rustc.version.to_string(),
            rustc_version_verbose: rustc.verbose_version.clone(),
            target_dir: ws.target_dir().as_path_unlocked().to_path_buf(),
            workspace_root: ws.root().to_path_buf(),
        });
    }

    Ok(logger)
}

/// Value of the last occurrence of a `-C` option in a list of rustc flags.
/// `None` means the flag was present without an explicit `=value`.
///
/// rustc honours the last occurrence of a codegen option. Both `-C foo` and
/// `-Cfoo` spellings are accepted, as well as `--codegen=foo`.
fn last_codegen_value<'a>(flags: &'a [String], name: &str) -> Option<Option<&'a str>> {
    let prefix = format!("{name}=");
    let mut found = None;
    let mut i = 0;

    while i < flags.len() {
        let flag = flags[i].as_str();
        let option = if flag == "-C" || flag == "--codegen" {
            i += 1;
            flags.get(i).map(|flag| flag.as_str())
        } else if let Some(value) = flag.strip_prefix("-C") {
            Some(value)
        } else {
            flag.strip_prefix("--codegen=")
        };

        if let Some(option) = option {
            let value = if option == name {
                Some(None)
            } else {
                option.strip_prefix(prefix.as_str()).map(Some)
            };
            if let Some(value) = value {
                found = Some(value);
            }
        }

        i += 1;
    }

    found
}

fn prefer_dynamic_from_flags(flags: &[String]) -> Option<bool> {
    last_codegen_value(flags, "prefer-dynamic")
        .map(|value| !matches!(value, Some("n" | "no" | "off" | "false" | "0")))
}

fn panic_abort_from_flags(flags: &[String]) -> bool {
    last_codegen_value(flags, "panic") == Some(Some("abort"))
}

/// Apple's linker refuses to link a shared-cache-eligible dylib (our
/// `/usr/lib` install_name) against a non-eligible one (rustc's `@rpath`
/// libstd). Opt out when std is linked dynamically.
fn needs_dyld_shared_cache_opt_out(os: &str, prefer_dynamic: bool) -> bool {
    prefer_dynamic && target::TargetFamily::from_os(os) == Some(target::TargetFamily::Apple)
}

#[derive(Debug, Default, Clone)]
struct StdlibArtifacts {
    /// Installed in libdir and referenced from the .pc file: the shared
    /// library on ELF/Mach-O, or the import library on Windows.
    library: Option<PathBuf>,
    /// The windows `std-<hash>.dll`, installed in bindir.
    dll: Option<PathBuf>,
    /// The windows-msvc `std-<hash>.pdb`, installed in bindir.
    pdb: Option<PathBuf>,
}

/// Locate the Rust standard library dylib shipped with the toolchain.
fn dynamic_stdlib_in(libdir: &Path) -> StdlibArtifacts {
    let mut found = StdlibArtifacts::default();
    let entries: Vec<PathBuf> = match std::fs::read_dir(libdir) {
        Ok(dir) => dir
            .filter_map(|entry| entry.ok())
            .map(|e| e.path())
            .collect(),
        Err(_) => return found,
    };

    for path in &entries {
        let name = path.file_name().unwrap().to_string_lossy();
        if name.starts_with("libstd-") && (name.ends_with(".so") || name.ends_with(".dylib")) {
            found.library = Some(path.clone());
            return found;
        }
    }

    // windows-gnu ships `libstd-<hash>.dll.a` plus `std-<hash>.dll`.
    if let Some(implib) = entries.iter().find(|path| {
        let name = path.file_name().unwrap().to_string_lossy();
        name.starts_with("libstd-") && name.ends_with(".dll.a")
    }) {
        let name = implib.file_name().unwrap().to_string_lossy();
        let hash = name
            .strip_prefix("libstd-")
            .and_then(|name| name.strip_suffix(".dll.a"));
        if let Some(hash) = hash {
            let dll_name = format!("std-{hash}.dll");
            found.dll = entries
                .iter()
                .find(|path| path.file_name().unwrap().to_string_lossy() == dll_name)
                .cloned();
        }
        found.library = Some(implib.clone());
    } else if let Some(implib) = entries.iter().find(|path| {
        let name = path.file_name().unwrap().to_string_lossy();
        name.starts_with("std-") && name.ends_with(".dll.lib")
    }) {
        // windows-msvc ships `std-<hash>.dll.lib`, `std-<hash>.dll` and
        // `std-<hash>.pdb`.
        let name = implib.file_name().unwrap().to_string_lossy();
        let hash = name
            .strip_prefix("std-")
            .and_then(|name| name.strip_suffix(".dll.lib"));
        if let Some(hash) = hash {
            let dll_name = format!("std-{hash}.dll");
            found.dll = entries
                .iter()
                .find(|path| path.file_name().unwrap().to_string_lossy() == dll_name)
                .cloned();
            let pdb_name = format!("std-{hash}.pdb");
            found.pdb = entries
                .iter()
                .find(|path| path.file_name().unwrap().to_string_lossy() == pdb_name)
                .cloned();
        }
        found.library = Some(implib.clone());
    }

    found
}

/// The linker flag naming the stdlib installed in `${libdir}`.
fn dynamic_stdlib_link_flag(path: &Path) -> String {
    let file_name = path.file_name().unwrap().to_string_lossy();
    if file_name.ends_with(".so") {
        // GNU ld accepts an exact filename only via `-l:`.
        format!("-l:{file_name}")
    } else if file_name.ends_with(".dll.lib") {
        // link.exe appends `.lib`, so the name must keep the `.dll` part.
        format!("-l{}", path.file_stem().unwrap().to_string_lossy())
    } else {
        // ld64 and GNU ld both accept the library stem. For a windows-gnu
        // import library `libstd-<hash>.dll.a` the stem is `std-<hash>`.
        let stem = path.file_stem().unwrap().to_string_lossy();
        let stem = stem.strip_prefix("lib").unwrap_or(&stem);
        let stem = stem.strip_suffix(".dll").unwrap_or(stem);
        format!("-l{stem}")
    }
}

/// Explicit resolution of the dynamic-stdlib decision.
///
/// Precedence: `--prefer-dynamic` CLI override, then each root's effective
/// rustflags. Deployment decisions are recorded per package so root order
/// cannot choose another package's standard library.
#[derive(Debug)]
struct DynamicStdlibDecision {
    cli_override: Option<bool>,
    /// First detected value, used only for override diagnostics.
    first_detected: Option<bool>,
    /// Root units disagree about `-C prefer-dynamic`.
    conflicting_roots: bool,
    /// `-C panic=abort` is in effect: incompatible with a dynamic stdlib.
    panic_abort: bool,
    /// The std dylib artifacts found in the toolchain sysroot.
    source: StdlibArtifacts,
    enabled_by_package: HashMap<PackageId, bool>,
}

impl DynamicStdlibDecision {
    fn new(cli_override: Option<bool>) -> Self {
        Self {
            cli_override,
            first_detected: None,
            conflicting_roots: false,
            panic_abort: false,
            source: StdlibArtifacts::default(),
            enabled_by_package: HashMap::new(),
        }
    }

    /// Observe one package root's effective rustflags and record its decision.
    fn observe(&mut self, id: PackageId, flags: &[String]) -> bool {
        let detected = prefer_dynamic_from_flags(flags);
        match (self.first_detected, detected) {
            (Some(first), Some(value)) if first != value => self.conflicting_roots = true,
            (None, Some(value)) => self.first_detected = Some(value),
            _ => {}
        }
        self.panic_abort |= panic_abort_from_flags(flags);
        let enabled = self.cli_override.or(detected).unwrap_or(false);
        self.enabled_by_package.insert(id, enabled);
        enabled
    }

    fn enabled_for(&self, id: &PackageId) -> bool {
        self.enabled_by_package.get(id).copied().unwrap_or(false)
    }

    /// Whether any package needs dynamic-stdlib warnings or artifacts.
    fn any_enabled(&self) -> bool {
        self.enabled_by_package.values().any(|enabled| *enabled)
    }

    /// Warnings emitted for the resolved decision, in a stable order.
    fn warnings(&self, library_types: LibraryTypes, crt_static: bool) -> Vec<String> {
        let mut warnings = Vec::new();
        let enabled = self.any_enabled();

        if enabled && library_types.only_staticlib() {
            warnings.push("`prefer-dynamic` has no effect on a staticlib: the Rust standard library is always linked statically".into());
        }
        if enabled && crt_static {
            warnings.push("`prefer-dynamic` cannot be combined with `--crt-static`: a static C runtime cannot supply a dynamic standard library".into());
        }
        if enabled && self.panic_abort {
            warnings.push(
                "`prefer-dynamic` cannot be combined with `-C panic=abort`: \
                 the dynamic standard library is built with unwinding"
                    .into(),
            );
        }
        if let (Some(overridden), Some(detected)) = (self.cli_override, self.first_detected) {
            if overridden != detected {
                warnings.push(format!(
                    "--prefer-dynamic={overridden} overrides the value `{detected}` from the effective rustflags"
                ));
            }
        }
        if self.conflicting_roots {
            let resolution = match self.cli_override {
                Some(overridden) => {
                    format!("--prefer-dynamic={overridden} overrides them for deployment")
                }
                None => "each package uses its own effective rustflags".to_string(),
            };
            warnings.push(format!(
                "root units have conflicting `-C prefer-dynamic` rustflags; {resolution}"
            ));
        }
        if enabled && self.source.library.is_none() {
            warnings.push(
                "cannot find a dynamic Rust standard library in the sysroot: \
                 the built library may fail to load at runtime"
                    .into(),
            );
        }

        warnings
    }
}

fn compile_with_exec(
    ws: &Workspace<'_>,
    options: &CompileOptions,
    rustc_target: &target::Target,
    root_output: &Path,
    args: &ArgMatches,
) -> CargoResult<(CompileOutcome, DynamicStdlibDecision)> {
    let parse_pass_output = cargo::diagnostics::passes::emit_parse_diagnostics(
        ws,
        cargo::diagnostics::rules::PARSE_PASS_RULES,
    )?;
    let interner = UnitInterner::new();
    let logger = build_logger(ws, options)?;

    let mut bcx = create_bcx(ws, options, &interner, logger.as_ref())?;
    let unit_graph = &bcx.unit_graph;
    let extra_compiler_args = &mut bcx.extra_compiler_args;
    let mut dynamic = DynamicStdlibDecision::new(args.get_one::<bool>("prefer_dynamic").copied());

    for unit in bcx.roots.iter() {
        let pkg = &unit.pkg;
        let capi_config = load_manifest_capi_config(pkg, rustc_target)?;
        let name = &capi_config.library.name;
        let install_paths = InstallPaths::new(name, rustc_target, args, &capi_config);
        let install_path_lib = install_paths.lib_install_dir(&capi_config);
        let pkg_rustflags = &capi_config.library.rustflags;

        let target_info = bcx.target_data.get_info(unit.kind);
        let mut effective_flags = target_info
            .map(|info| info.rustflags.iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        // cargo-c's own rustflags are injected after cargo's flags and win.
        effective_flags.extend(pkg_rustflags.iter().cloned());
        let enabled_for_unit = dynamic.observe(pkg.package_id(), &effective_flags);

        if enabled_for_unit && dynamic.source.library.is_none() && dynamic.source.dll.is_none() {
            if let Some(info) = target_info {
                dynamic.source = dynamic_stdlib_in(&info.sysroot_target_libdir);
            }
        }

        let mut leaf_args: Vec<String> = rustc_target
            .shared_object_link_args(&capi_config, &install_path_lib, root_output)
            .into_iter()
            .flat_map(|l| ["-C".to_string(), format!("link-arg={l}")])
            .collect();

        leaf_args.extend(pkg_rustflags.clone());

        leaf_args.push("--cfg".into());
        leaf_args.push("cargo_c".into());

        leaf_args.push("--print".into());
        leaf_args.push("native-static-libs".into());

        if args.flag("crt_static") {
            leaf_args.push("-C".into());
            leaf_args.push("target-feature=+crt-static".into());
        }

        if needs_dyld_shared_cache_opt_out(&rustc_target.os, enabled_for_unit) {
            leaf_args.push("-C".into());
            leaf_args.push("link-arg=-Wl,-not_for_dyld_shared_cache".into());
        }

        extra_compiler_args.insert(unit.clone(), leaf_args.to_owned());

        for dep in unit_graph[unit].iter() {
            set_deps_args(dep, unit_graph, extra_compiler_args, pkg_rustflags);
        }
    }

    if options.build_config.unit_graph {
        unit_graph::emit_serialized_unit_graph(&bcx.roots, &bcx.unit_graph, ws.gctx())?;
        return Ok((CompileOutcome::UnitGraph, dynamic));
    }
    cargo::workspace::gc::auto_gc(bcx.gctx);
    let cx = cargo::compiler::BuildRunner::new(&bcx)?;

    if options.build_config.dry_run {
        cx.dry_run()?;
        return Ok((CompileOutcome::DryRun, dynamic));
    }

    let exec = Arc::new(Exec::default());
    let r = cx.compile(&(exec.clone() as Arc<dyn Executor>))?;

    if ws.gctx().warning_handling()? == WarningHandling::Deny
        && (r.lint_warning_count + parse_pass_output.lint_warning_count) > 0
    {
        anyhow::bail!("warnings are denied by `build.warnings` configuration")
    }

    let out_dirs = r
        .cdylibs
        .iter()
        .filter_map(|l| {
            let id = l.unit.pkg.package_id();
            l.script_metas.iter().flatten().find_map(|m| {
                if let Some(env) = r.extra_env.get(m) {
                    env.iter().find_map(|e| {
                        if e.0 == "OUT_DIR" {
                            Some((id, PathBuf::from(&e.1)))
                        } else {
                            None
                        }
                    })
                } else {
                    None
                }
            })
        })
        .collect();

    Ok((CompileOutcome::Compiled(exec.outputs(out_dirs)), dynamic))
}

#[derive(Debug)]
pub struct CPackage {
    pub version: Version,
    pub root_path: PathBuf,
    pub capi_config: CApiConfig,
    pub build_targets: BuildTargets,
    pub install_paths: InstallPaths,
    /// The toolchain std dylib or import library to deploy in libdir.
    pub dynamic_stdlib: Option<PathBuf>,
    /// The windows std DLL to deploy in bindir.
    pub dynamic_stdlib_dll: Option<PathBuf>,
    /// The windows-msvc std PDB to deploy in bindir.
    pub dynamic_stdlib_pdb: Option<PathBuf>,
    finger_print: FingerPrint,
}

impl CPackage {
    fn from_package(
        pkg: &mut Package,
        args: &ArgMatches,
        library_types: LibraryTypes,
        rustc_target: &target::Target,
        root_output: &Path,
    ) -> anyhow::Result<CPackage> {
        let id = pkg.package_id();
        let version = pkg.version().clone();
        let root_path = pkg.root().to_path_buf();
        let capi_config = load_manifest_capi_config(pkg, rustc_target)?;

        patch_target(pkg, library_types, &capi_config)?;

        let name = &capi_config.library.name;

        let install_paths = InstallPaths::new(name, rustc_target, args, &capi_config);
        let build_targets = BuildTargets::new(
            name,
            rustc_target,
            root_output,
            library_types,
            &capi_config,
            args.get_flag("meson"),
        )?;

        let finger_print = FingerPrint::new(
            &id,
            root_output,
            &build_targets,
            &install_paths,
            &capi_config,
        );

        Ok(CPackage {
            version,
            root_path,
            capi_config,
            build_targets,
            install_paths,
            dynamic_stdlib: None,
            dynamic_stdlib_dll: None,
            dynamic_stdlib_pdb: None,
            finger_print,
        })
    }

    /// Transition a prepared package to its built state. `cbuild` calls this
    /// for every returned package; `cinstall` and `ctest` expect built packages.
    fn finish_build(
        &mut self,
        static_libs: String,
        dynamic_stdlib: &StdlibArtifacts,
        out_dir: Option<&Path>,
    ) -> anyhow::Result<()> {
        self.finger_print.static_libs = static_libs;
        self.finger_print.out_dir = out_dir.map(Path::to_path_buf);
        self.dynamic_stdlib.clone_from(&dynamic_stdlib.library);
        self.dynamic_stdlib_dll.clone_from(&dynamic_stdlib.dll);
        self.dynamic_stdlib_pdb.clone_from(&dynamic_stdlib.pdb);
        self.build_targets
            .extra
            .setup(&self.capi_config, &self.root_path, out_dir)?;
        Ok(())
    }
}

fn deprecation_warnings(ws: &Workspace, args: &ArgMatches) -> anyhow::Result<()> {
    if args.contains_id("dlltool") {
        ws.gctx()
        .shell()
        .warn("The `dlltool` support is now builtin. The cli option is deprecated and will be removed in the future")?;
    }

    Ok(())
}

/// What library types to build
#[derive(Debug, Clone, Copy)]
pub struct LibraryTypes {
    pub staticlib: bool,
    pub cdylib: bool,
    pub rlib: bool,
}

impl LibraryTypes {
    fn from_target(target: &target::Target) -> Self {
        // for os == "none", cdylib does not make sense. By default cdylib is also not built on
        // musl, but that can be overriden by the user. That is useful when musl is being used as
        // main libc, e.g. in Alpine, Gentoo and OpenWRT
        //
        // See also
        //
        // - https://github.com/lu-zero/cargo-c?tab=readme-ov-file#shared-libraries-are-not-built-on-musl-systems
        // - https://github.com/lu-zero/cargo-c/issues/180
        Self {
            staticlib: true,
            cdylib: target.os != "none",
            rlib: false,
        }
    }

    fn from_args(
        target: &target::Target,
        args: &ArgMatches,
        want_rlib: bool,
    ) -> anyhow::Result<Self> {
        let library_types = Self {
            rlib: want_rlib,
            ..match args.get_many::<String>("library-type") {
                Some(library_types) => Self::from_library_types(target, library_types),
                None => Self::from_target(target),
            }
        };
        library_types.validate(target)?;
        Ok(library_types)
    }

    fn validate(self, target: &target::Target) -> anyhow::Result<()> {
        if !self.staticlib && !self.cdylib {
            anyhow::bail!(
                "no C library type selected for target `{}-{}`; select at least one of `staticlib` or `cdylib`",
                target.os, target.env
            );
        }
        Ok(())
    }

    fn from_library_types<S: AsRef<str>>(
        target: &target::Target,
        library_types: impl Iterator<Item = S>,
    ) -> Self {
        let (mut staticlib, mut cdylib) = (false, false);

        for library_type in library_types {
            staticlib |= library_type.as_ref().eq_ignore_ascii_case("staticlib");
            cdylib |= library_type.as_ref().eq_ignore_ascii_case("cdylib");
        }

        // when os is none, a cdylib cannot be produced
        // forcing a cdylib for musl is allowed here (see [`LibraryTypes::from_target`])
        cdylib &= target.os != "none";

        Self {
            staticlib,
            cdylib,
            rlib: false,
        }
    }

    const fn only_staticlib(self) -> bool {
        self.staticlib && !self.cdylib
    }

    const fn only_cdylib(self) -> bool {
        self.cdylib && !self.staticlib
    }
}

fn static_libraries(link_line: &str, rustc_target: &target::Target) -> String {
    link_line
        .trim()
        .split(' ')
        .filter(|s| {
            if rustc_target.env == "msvc" && s.starts_with("/defaultlib") {
                return false;
            }
            !s.is_empty()
        })
        .map(|lib| {
            if rustc_target.env == "msvc" && lib.ends_with(".lib") {
                return format!("-l{}", lib.trim_end_matches(".lib"));
            }
            lib.trim().to_string()
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build the requested C API packages.
///
/// Unit-graph and dry-run outcomes return no packages. Callers must check the
/// returned compile options before running post-build steps.
pub fn cbuild(
    ws: &mut Workspace,
    config: &GlobalContext,
    args: &ArgMatches,
    default_profile: &str,
    tests: bool,
) -> anyhow::Result<(Vec<CPackage>, CompileOptions)> {
    deprecation_warnings(ws, args)?;

    let (target, is_target_overridden) = match args.targets()?.as_slice() {
        [] => (config.load_global_rustc(Some(ws))?.host.to_string(), false),
        [target] => (target.to_string(), true),
        [..] => anyhow::bail!("Multiple targets not supported yet"),
    };

    let rustc_target = target::Target::new(Some(&target), is_target_overridden)?;

    let library_types = LibraryTypes::from_args(&rustc_target, args, tests)?;

    let profile = args.get_profile_name(default_profile, ProfileChecking::Custom)?;

    let profiles = Profiles::new(ws, profile)?;

    let mut compile_opts = compile_options(ws, config, args, profile, UserIntent::Build)?;

    // TODO: there must be a simpler way to get the right path.
    let root_output = ws
        .target_dir()
        .as_path_unlocked()
        .to_path_buf()
        .join(PathBuf::from(target))
        .join(profiles.get_dir_name());

    let mut members = Vec::new();
    let mut cache_states = Vec::new();

    let requested: Vec<_> = compile_opts
        .spec
        .get_packages(ws)?
        .iter()
        .map(|p| p.package_id())
        .collect();

    let capi_feature = InternedString::new("capi");
    let is_relevant_package = |package: &Package| {
        package.library().is_some()
            && package.summary().features().contains_key(&capi_feature)
            && requested.contains(&package.package_id())
    };

    for m in ws.members_mut().filter(|p| is_relevant_package(p)) {
        let cpkg = CPackage::from_package(m, args, library_types, &rustc_target, &root_output)?;

        cache_states.push(cpkg.finger_print.state());
        members.push(cpkg);
    }

    let pristine = cache_states
        .iter()
        .any(|state| matches!(state, CacheState::Stale));

    // If the cache is somehow missing force a full rebuild; restore the
    // previous value afterwards so subsequent tests do not trigger a rebuild.
    let previous_force_rebuild = compile_opts.build_config.force_rebuild;
    compile_opts.build_config.force_rebuild |= pristine;
    let (outcome, dynamic) =
        compile_with_exec(ws, &compile_opts, &rustc_target, &root_output, args)?;
    compile_opts.build_config.force_rebuild = previous_force_rebuild;

    for warning in dynamic.warnings(library_types, args.flag("crt_static")) {
        ws.gctx().shell().warn(warning)?;
    }

    let outputs = match outcome {
        // No rustc ran, so there are no built packages to hand to install/test.
        CompileOutcome::UnitGraph | CompileOutcome::DryRun => {
            return Ok((Vec::new(), compile_opts));
        }
        CompileOutcome::Compiled(outputs) => outputs,
    };

    let empty_stdlib = StdlibArtifacts::default();

    for (cpkg, cache_state) in members.iter_mut().zip(&cache_states) {
        let cached_out_dir = match cache_state {
            CacheState::Valid { out_dir, .. } => out_dir.as_deref(),
            CacheState::Stale => None,
        };
        let freshness = outputs.for_package(
            &cpkg.finger_print.id,
            cache_state,
            library_types,
            &rustc_target,
        )?;
        let rebuilt = freshness.rebuilt();
        let out_dir = outputs
            .out_dirs
            .get(&cpkg.finger_print.id)
            .map(|p| p.as_path())
            .or(if rebuilt { None } else { cached_out_dir });
        let pkg_config_static_libs = freshness.pkg_config_static_libs();

        let deployed_stdlib = if dynamic.enabled_for(&cpkg.finger_print.id) && library_types.cdylib
        {
            &dynamic.source
        } else {
            &empty_stdlib
        };
        cpkg.finish_build(freshness.static_libs().to_owned(), deployed_stdlib, out_dir)?;

        if cpkg.capi_config.header.generation {
            let mut header_name = PathBuf::from(&cpkg.capi_config.header.name);
            header_name.set_extension("h");
            let from = root_output.join(&header_name);
            let to = Path::new(&cpkg.capi_config.header.subdirectory).join(&header_name);
            cpkg.build_targets.extra.include.push((from, to));
        }

        // A rebuilt package generates the auxiliary files and updates the cache.
        if rebuilt {
            let name = &cpkg.capi_config.library.name;
            let capi_config = &cpkg.capi_config;
            let build_targets = &cpkg.build_targets;

            let mut pc = PkgConfig::from_workspace(name, &cpkg.install_paths, args, capi_config);
            if library_types.only_staticlib() {
                pc.add_lib(pkg_config_static_libs);
            }
            pc.add_lib_private(pkg_config_static_libs);
            if let Some(stdlib) = &cpkg.dynamic_stdlib {
                // The stdlib is installed in $PREFIX/lib, which may not be
                // covered by ${libdir} when install_subdir is in effect.
                pc.add_plain_libdir();
                pc.add_lib(dynamic_stdlib_link_flag(stdlib));
            }

            build_pc_files(ws, &capi_config.pkg_config.filename, &root_output, &pc)?;

            if let Some(cmake) = capi_config.enabled_cmake_config() {
                let cmake = cmake_config(
                    cmake,
                    capi_config,
                    build_targets,
                    &cpkg.install_paths,
                    pkg_config_static_libs,
                    cpkg.dynamic_stdlib.as_deref(),
                    &rustc_target,
                )?;
                build_cmake_files(ws, &root_output, &cmake)?;
            }

            if !library_types.only_staticlib() && capi_config.library.import_library {
                let lib_name = name;
                build_def_file(ws, lib_name, &rustc_target, &root_output)?;
                build_implib_file(ws, build_targets, lib_name, &rustc_target, &root_output)?;
            }

            if capi_config.header.enabled {
                let header_name = &capi_config.header.name;
                let emit_version_constants = capi_config.header.emit_version_constants;
                if capi_config.header.generation {
                    build_include_file(
                        ws,
                        header_name,
                        emit_version_constants.then_some(&cpkg.version),
                        &root_output,
                        &cpkg.root_path,
                    )?;
                }

                copy_prebuilt_include_file(ws, build_targets, &root_output)?;
            }

            if name.contains('-') {
                let from_build_targets = BuildTargets::new(
                    &name.replace('-', "_"),
                    &rustc_target,
                    &root_output,
                    library_types,
                    capi_config,
                    args.get_flag("meson"),
                )?;

                if let (Some(from_static_lib), Some(to_static_lib)) = (
                    from_build_targets.static_lib.as_ref(),
                    build_targets.static_lib.as_ref(),
                ) {
                    copy(from_static_lib, to_static_lib)?;
                }
                if let (Some(from_shared_lib), Some(to_shared_lib)) = (
                    from_build_targets.shared_lib.as_ref(),
                    build_targets.shared_lib.as_ref(),
                ) {
                    copy(from_shared_lib, to_shared_lib)?;
                }
                if let (Some(from_debug_info), Some(to_debug_info)) = (
                    from_build_targets.debug_info.as_ref(),
                    build_targets.debug_info.as_ref(),
                ) {
                    if from_debug_info.exists() {
                        create_dir_all(path_parent(
                            to_debug_info,
                            "debugging information destination",
                        )?)?;
                        if from_debug_info.is_dir() {
                            let files =
                                from_debug_info.read_dir()?.collect::<Result<Vec<_>, _>>()?;
                            for f in files.iter() {
                                let src = f.path();
                                let file_name = src.strip_prefix(from_debug_info)?;
                                let dst = to_debug_info.join(file_name);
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
                                copy(src, dst)?;
                            }
                        } else {
                            copy(from_debug_info, to_debug_info)?;
                        }
                    }
                }
            }

            // `static_libs` in the cache is in linker-native syntax.
            cpkg.finger_print.store()?;
        }

        ws.gctx().shell().verbose(|s| {
            let path = &format!("PKG_CONFIG_PATH=\"{}\"", root_output.display());
            s.note(path)
        })?;
    }

    Ok((members, compile_opts))
}

pub fn ctest(
    ws: &Workspace,
    args: &ArgMatches,
    packages: &[CPackage],
    mut compile_opts: CompileOptions,
) -> CliResult {
    compile_opts.build_config.requested_profile =
        args.get_profile_name("test", ProfileChecking::Custom)?;
    compile_opts.build_config.intent = UserIntent::Test;

    compile_opts.filter = ops::CompileFilter::new(
        LibRule::Default,   // compile the library, so the unit tests can be run filtered
        FilterRule::none(), // we do not have binaries
        FilterRule::All,    // compile the tests, so the integration tests can be run filtered
        FilterRule::none(), // specify --examples to unit test binaries filtered
        FilterRule::none(), // specify --benches to unit test benchmarks filtered
    );

    compile_opts.target_rustc_args = None;

    let ops = ops::TestOptions {
        no_run: args.flag("no-run"),
        no_fail_fast: args.flag("no-fail-fast"),
        compile_opts,
    };

    let test_args = args.get_one::<String>("TESTNAME").into_iter();
    let test_args = test_args.chain(args.get_many::<String>("args").unwrap_or_default());
    let test_args = test_args.map(String::as_str).collect::<Vec<_>>();

    use std::ffi::OsString;

    let mut cflags = OsString::new();

    for pkg in packages {
        let static_lib_path = pkg.build_targets.static_lib.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "ctest requires a static library for package `{}`; select `staticlib` with `--library-type staticlib`",
                pkg.capi_config.library.name
            )
        })?;
        let builddir = path_parent(static_lib_path, "static library output")?;

        cflags.push("-I");
        cflags.push(builddir);
        cflags.push(" ");

        // We push the full path here to work around macos ld not supporting the -l:{filename} syntax
        cflags.push(static_lib_path);

        // We push the static_libs as CFLAGS as well to avoid mangling the options on msvc
        cflags.push(" ");
        cflags.push(&pkg.finger_print.static_libs);
    }

    std::env::set_var("INLINE_C_RS_CFLAGS", cflags);

    ops::run_tests(ws, &ops, &test_args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use semver::Version;

    fn make_test_library_config(version: &str) -> LibraryCApiConfig {
        LibraryCApiConfig {
            name: "example".to_string(),
            version: Version::parse(version).unwrap(),
            install_subdir: None,
            versioning: true,
            version_suffix_components: None,
            import_library: true,
            rustflags: vec![],
            plugin: false,
        }
    }

    fn test_package_id(name: &str) -> PackageId {
        PackageId::new(
            name.into(),
            Version::parse("0.1.0").unwrap(),
            cargo::workspace::SourceId::for_path(&std::env::temp_dir()).unwrap(),
        )
    }

    fn test_rustc_target() -> target::Target {
        target::Target {
            is_target_overridden: false,
            arch: "x86_64".into(),
            os: "linux".into(),
            env: "gnu".into(),
            cfg: Vec::new(),
            target: None,
        }
    }

    fn test_library_types() -> LibraryTypes {
        LibraryTypes {
            staticlib: true,
            cdylib: true,
            rlib: false,
        }
    }

    #[test]
    fn library_types_require_a_c_library() {
        let mut bare_metal = test_rustc_target();
        bare_metal.os = "none".into();
        assert!(LibraryTypes::from_target(&bare_metal)
            .validate(&bare_metal)
            .is_ok());
        let types = LibraryTypes::from_library_types(&bare_metal, ["cdylib"].into_iter());
        let error = types.validate(&bare_metal).unwrap_err();
        assert!(error.to_string().contains("at least one"));

        let linux = test_rustc_target();
        let empty = LibraryTypes::from_library_types(&linux, std::iter::empty::<&str>());
        assert!(empty.validate(&linux).is_err());
        assert!(
            LibraryTypes::from_library_types(&linux, ["staticlib"].into_iter())
                .validate(&linux)
                .is_ok()
        );
        let cdylib = LibraryTypes::from_library_types(&linux, ["cdylib"].into_iter());
        assert!(cdylib.validate(&linux).is_ok());
        assert!(cdylib.only_cdylib());

        let mixed_case =
            LibraryTypes::from_library_types(&linux, ["StAtIcLiB", "CdYlIb"].into_iter());
        assert!(mixed_case.staticlib && mixed_case.cdylib);
        assert!(mixed_case.validate(&linux).is_ok());
    }

    #[test]
    fn cmake_include_stripping_uses_logical_pkg_config_root() {
        for (components, expected) in [
            (0, "/usr/include/foo/bar"),
            (1, "/usr/include/foo"),
            (2, "/usr/include"),
            (3, "/"),
            (99, "/"),
        ] {
            assert_eq!(
                crate::gen::cmake::cmake_includedir(
                    Path::new("/usr/include"),
                    "foo/bar",
                    components,
                ),
                PathBuf::from(expected),
                "components={components}"
            );
        }
    }

    #[test]
    fn cmake_config_soname_matches_target_linker() {
        let paths = InstallPaths {
            subdir_name: "example".into(),
            destdir: None,
            prefix: "/usr".into(),
            libdir: "/usr/lib".into(),
            includedir: "/usr/include".into(),
            datadir: "/usr/share".into(),
            bindir: "/usr/bin".into(),
            pkgconfigdir: "/usr/lib/pkgconfig".into(),
        };

        for (os, expected_file, expected_soname) in [
            ("android", "libexample.so.1.2.3", Some("libexample.so")),
            ("linux", "libexample.so.1.2.3", Some("libexample.so.1")),
            ("none", "libexample.so", None),
            ("emscripten", "libexample.so", None),
        ] {
            let mut rustc_target = test_rustc_target();
            rustc_target.os = os.into();
            let capi_config = CApiConfig {
                header: HeaderCApiConfig {
                    name: "example".into(),
                    subdirectory: "example".into(),
                    generation: true,
                    enabled: true,
                    emit_version_constants: true,
                },
                pkg_config: PkgConfigCApiConfig {
                    name: "example".into(),
                    filename: "example".into(),
                    description: String::new(),
                    version: "1.2.3".into(),
                    requires: None,
                    requires_private: None,
                    cflags: None,
                    strip_include_path_components: 0,
                },
                library: make_test_library_config("1.2.3"),
                install: InstallCApiConfig::default(),
                cmake: Some(CMakeCApiConfig {
                    name: "example".into(),
                    namespace: "Example".into(),
                    target: "example".into(),
                }),
            };
            let build_targets = BuildTargets::new(
                "example",
                &rustc_target,
                Path::new("/out"),
                LibraryTypes {
                    staticlib: false,
                    cdylib: true,
                    rlib: false,
                },
                &capi_config,
                false,
            )
            .unwrap();
            let config = cmake_config(
                capi_config.cmake.as_ref().unwrap(),
                &capi_config,
                &build_targets,
                &paths,
                "",
                None,
                &rustc_target,
            )
            .unwrap();

            match config.shared {
                Some(crate::gen::cmake::SharedLibrary::Unix { file, soname }) => {
                    assert_eq!(file, expected_file, "unexpected location for {os}");
                    assert_eq!(
                        soname.as_deref(),
                        expected_soname,
                        "unexpected SONAME for {os}"
                    );
                }
                _ => panic!("expected a Unix shared library for {os}"),
            }
        }
    }

    #[test]
    fn build_outputs_are_resolved_per_package() {
        let dirty_id = test_package_id("dirty");
        let fresh_id = test_package_id("fresh");
        let outputs = BuildOutputs {
            rebuilt: HashSet::from([dirty_id.clone()]),
            link_line: HashMap::from([(dirty_id.clone(), " -lc".to_string())]),
            out_dirs: HashMap::new(),
        };
        let rustc_target = test_rustc_target();

        let dirty = outputs
            .for_package(
                &dirty_id,
                &CacheState::Stale,
                test_library_types(),
                &rustc_target,
            )
            .unwrap();
        assert!(dirty.rebuilt());
        assert_eq!(dirty.static_libs(), " -lc");

        let fresh = outputs
            .for_package(
                &fresh_id,
                &CacheState::Valid {
                    static_libs: " -lc -lm".into(),
                    out_dir: None,
                },
                test_library_types(),
                &rustc_target,
            )
            .unwrap();
        assert!(!fresh.rebuilt());
        assert_eq!(fresh.static_libs(), " -lc -lm");
        assert_eq!(fresh.pkg_config_static_libs(), "");
    }

    #[test]
    fn stale_cache_without_rebuild_is_an_error() {
        let error = BuildOutputs::default()
            .for_package(
                &test_package_id("stale"),
                &CacheState::Stale,
                test_library_types(),
                &test_rustc_target(),
            )
            .unwrap_err();
        assert!(error.to_string().contains("did not rebuild"));
    }

    #[test]
    fn cache_state_tracks_fingerprint_validity() {
        use cargo::workspace::SourceId;

        let dir = std::env::temp_dir().join(format!("cargo-c-cache-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let static_lib = dir.join("libfoo.a");
        std::fs::write(&static_lib, b"contents").unwrap();
        let auxiliary_files = [
            "foo.pc",
            "foo-uninstalled.pc",
            "foo-config.cmake",
            "foo-config-version.cmake",
            "foo.h",
        ];
        for file in &auxiliary_files {
            std::fs::write(dir.join(file), b"contents").unwrap();
        }

        let capi_config = CApiConfig {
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
                install_subdir: None,
                versioning: true,
                version_suffix_components: None,
                import_library: true,
                rustflags: Vec::new(),
                plugin: false,
            },
            install: InstallCApiConfig::default(),
            cmake: Some(CMakeCApiConfig {
                name: "foo".into(),
                namespace: "Foo".into(),
                target: "foo".into(),
            }),
        };
        let install_paths = InstallPaths {
            subdir_name: "foo".into(),
            destdir: None,
            prefix: "/usr".into(),
            libdir: "/usr/lib".into(),
            includedir: "/usr/include".into(),
            datadir: "/usr/share".into(),
            bindir: "/usr/bin".into(),
            pkgconfigdir: "/usr/lib/pkgconfig".into(),
        };
        let rustc_target = target::Target::new(Some("x86_64-unknown-linux-gnu"), false).unwrap();
        let build_targets = BuildTargets::new(
            "foo",
            &rustc_target,
            &dir,
            LibraryTypes {
                staticlib: true,
                cdylib: false,
                rlib: false,
            },
            &capi_config,
            false,
        )
        .unwrap();
        let id = PackageId::new(
            "foo".into(),
            Version::parse("0.1.0").unwrap(),
            SourceId::for_path(&dir).unwrap(),
        );
        let mut fp = FingerPrint::new(&id, &dir, &build_targets, &install_paths, &capi_config);

        assert!(matches!(fp.state(), CacheState::Stale));

        fp.static_libs = "-lc".into();
        fp.store().unwrap();
        assert!(matches!(
            fp.state(),
            CacheState::Valid { static_libs, .. } if static_libs == "-lc"
        ));
        let next_invocation =
            FingerPrint::new(&id, &dir, &build_targets, &install_paths, &capi_config);
        assert!(matches!(
            next_invocation.state(),
            CacheState::Valid { out_dir: None, .. }
        ));

        let out_dir = dir.join("build/foo/out");
        std::fs::create_dir_all(&out_dir).unwrap();
        fp.out_dir = Some(out_dir.clone());
        fp.store().unwrap();
        let next_invocation =
            FingerPrint::new(&id, &dir, &build_targets, &install_paths, &capi_config);
        assert!(matches!(
            next_invocation.state(),
            CacheState::Valid { out_dir: cached, .. }
                if cached.as_deref() == Some(out_dir.as_path())
        ));
        std::fs::remove_dir_all(&out_dir).unwrap();
        assert!(matches!(next_invocation.state(), CacheState::Stale));
        std::fs::create_dir_all(&out_dir).unwrap();

        for file in &auxiliary_files {
            let path = dir.join(file);
            std::fs::remove_file(&path).unwrap();
            assert!(matches!(fp.state(), CacheState::Stale), "{file}");
            std::fs::write(&path, b"contents").unwrap();
            assert!(
                matches!(
                    fp.state(),
                    CacheState::Valid { static_libs, .. } if static_libs == "-lc"
                ),
                "{file}"
            );
        }

        std::fs::write(
            fp.path(),
            "hash = \"0\"\nstatic_libs = \"-lc\"\nformat = 1\n",
        )
        .unwrap();
        assert!(
            matches!(fp.state(), CacheState::Stale),
            "a current-format cache with the wrong hash must be stale"
        );

        let current_hash = fp.hash().unwrap().unwrap();
        std::fs::write(
            fp.path(),
            format!("hash = \"{current_hash}\"\nstatic_libs = \"-lc\"\n"),
        )
        .unwrap();
        assert!(
            matches!(fp.state(), CacheState::Stale),
            "an old cache format must be rebuilt once even when its hash matches"
        );

        fp.store().unwrap();
        assert!(matches!(fp.state(), CacheState::Valid { .. }));
        fp.out_dir = None;
        fp.store().unwrap();
        let next_invocation =
            FingerPrint::new(&id, &dir, &build_targets, &install_paths, &capi_config);
        assert!(matches!(
            next_invocation.state(),
            CacheState::Valid { out_dir: None, .. }
        ));

        std::fs::remove_file(&static_lib).unwrap();
        assert!(matches!(fp.state(), CacheState::Stale));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn fingerprint_config(import_library: bool) -> CApiConfig {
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
                import_library,
                ..make_test_library_config("0.1.0")
            },
            install: InstallCApiConfig::default(),
            cmake: None,
        }
    }

    fn windows_fingerprint(
        dir: &Path,
        triple: &str,
        library_types: LibraryTypes,
        import_library: bool,
    ) -> FingerPrint {
        let rustc_target = target::Target::new(Some(triple), false).unwrap();
        let capi_config = fingerprint_config(import_library);
        let build_targets = BuildTargets::new(
            "foo",
            &rustc_target,
            dir,
            library_types,
            &capi_config,
            false,
        )
        .unwrap();
        let install_paths = InstallPaths {
            subdir_name: "foo".into(),
            destdir: None,
            prefix: "/usr".into(),
            libdir: "/usr/lib".into(),
            includedir: "/usr/include".into(),
            datadir: "/usr/share".into(),
            bindir: "/usr/bin".into(),
            pkgconfigdir: "/usr/lib/pkgconfig".into(),
        };
        FingerPrint::new(
            &test_package_id("foo"),
            dir,
            &build_targets,
            &install_paths,
            &capi_config,
        )
    }

    fn write_fingerprint_files(dir: &Path, files: &[&str]) {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        for file in files {
            std::fs::write(dir.join(file), b"contents").unwrap();
        }
    }

    #[test]
    fn fingerprint_tracks_generated_windows_import_outputs() {
        let dir = std::env::temp_dir().join(format!(
            "cargo-c-fingerprint-generated-{}",
            std::process::id()
        ));
        write_fingerprint_files(
            &dir,
            &[
                "foo.dll",
                "foo.lib",
                "foo.h",
                "foo.pc",
                "foo-uninstalled.pc",
            ],
        );
        let fp = windows_fingerprint(&dir, "x86_64-pc-windows-msvc", test_library_types(), true);

        fp.store().unwrap();
        assert!(
            matches!(fp.state(), CacheState::Stale),
            "missing .def and import library must invalidate the cache"
        );

        for file in ["foo.def", "foo.dll.lib"] {
            std::fs::write(dir.join(file), b"contents").unwrap();
        }
        fp.store().unwrap();
        assert!(matches!(fp.state(), CacheState::Valid { .. }));

        std::fs::remove_file(dir.join("foo.dll.lib")).unwrap();
        assert!(
            matches!(fp.state(), CacheState::Stale),
            "removing the import library must invalidate the cache"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fingerprint_ignores_ungenerated_windows_import_outputs() {
        let both = test_library_types();
        let static_only = LibraryTypes {
            staticlib: true,
            cdylib: false,
            rlib: false,
        };
        let shared_only = LibraryTypes {
            staticlib: false,
            cdylib: true,
            rlib: false,
        };
        let cases: &[(&str, &str, LibraryTypes, bool, &[&str])] = &[
            (
                "static-only",
                "x86_64-pc-windows-msvc",
                static_only,
                true,
                &["foo.lib", "foo.h", "foo.pc", "foo-uninstalled.pc"],
            ),
            (
                "import-disabled-msvc",
                "x86_64-pc-windows-msvc",
                shared_only,
                false,
                &["foo.dll", "foo.h", "foo.pc", "foo-uninstalled.pc"],
            ),
            (
                "import-disabled-gnu",
                "x86_64-pc-windows-gnu",
                shared_only,
                false,
                &[
                    "foo.dll",
                    "foo.def",
                    "foo.h",
                    "foo.pc",
                    "foo-uninstalled.pc",
                ],
            ),
            (
                "shared-msvc",
                "x86_64-pc-windows-msvc",
                both,
                true,
                &[
                    "foo.dll",
                    "foo.lib",
                    "foo.def",
                    "foo.dll.lib",
                    "foo.h",
                    "foo.pc",
                    "foo-uninstalled.pc",
                ],
            ),
        ];

        for (name, triple, library_types, import_library, files) in cases {
            let dir = std::env::temp_dir()
                .join(format!("cargo-c-fingerprint-{name}-{}", std::process::id()));
            write_fingerprint_files(&dir, files);
            let fp = windows_fingerprint(&dir, triple, *library_types, *import_library);
            fp.store().unwrap();
            assert!(fp.hash().unwrap().is_some(), "{name}");
            assert!(matches!(fp.state(), CacheState::Valid { .. }), "{name}");

            let next_invocation =
                windows_fingerprint(&dir, triple, *library_types, *import_library);
            assert!(
                matches!(next_invocation.state(), CacheState::Valid { .. }),
                "{name}"
            );
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn unix_basename_adds_lib_prefix_by_default() {
        let library = make_test_library_config("0.1.0");
        assert_eq!(library.unix_basename(), "libexample");
    }

    #[test]
    fn unix_basename_drops_lib_prefix_for_plugin() {
        let mut library = make_test_library_config("0.1.0");
        library.plugin = true;
        library.name = "pam_cgroup".into();
        assert_eq!(library.unix_basename(), "pam_cgroup");
    }

    #[test]
    fn manifest_cmake_config_is_validated() {
        let pkg_config = PkgConfigCApiConfig {
            name: "foo".into(),
            filename: "foo".into(),
            description: String::new(),
            version: "1.2.3".into(),
            requires: None,
            requires_private: None,
            cflags: None,
            strip_include_path_components: 0,
        };
        let library = make_test_library_config("1.2.3");
        let resolve =
            |value: &toml::Value| resolve_cmake_config(Some(value), &pkg_config, &library);

        let defaults = toml::Value::Table(Default::default());
        let parsed = resolve(&defaults).unwrap().unwrap();
        assert_eq!(parsed.name, "foo");
        assert_eq!(parsed.namespace, "foo");
        assert_eq!(parsed.target, "example");

        let custom = toml::from_str::<toml::Value>(
            "name = \"Foo-1\"\nnamespace = \"Foo::Bar\"\ntarget = \"foo+bar\"",
        )
        .unwrap();
        let parsed = resolve(&custom).unwrap().unwrap();
        assert_eq!(parsed.name, "Foo-1");
        assert_eq!(parsed.namespace, "Foo::Bar");
        assert_eq!(parsed.target, "foo+bar");

        let non_table = toml::Value::String("foo".into());
        assert!(resolve(&non_table)
            .unwrap_err()
            .to_string()
            .contains("not a table"));

        for (source, key) in [
            ("name = \"\"", "name"),
            ("name = \".\"", "name"),
            ("name = \"..\"", "name"),
            ("name = \"../evil\"", "name"),
            ("name = \"foo/bar\"", "name"),
            ("namespace = \"Foo::\"", "namespace"),
            ("namespace = \"Foo::..\"", "namespace"),
            ("namespace = \"Foo Bar\"", "namespace"),
            ("target = \"\"", "target"),
            ("target = \"bad;target\"", "target"),
            ("name = 1", "name"),
        ] {
            let value = toml::from_str::<toml::Value>(source).unwrap();
            let error = resolve(&value).unwrap_err().to_string();
            assert!(
                error.contains(&format!("cmake.{key}")),
                "unexpected error for {source}: {error}"
            );
        }
        assert!(resolve_cmake_config(None, &pkg_config, &library)
            .unwrap()
            .is_none());
    }

    #[test]
    fn library_flags_keep_base_then_matching_target_order() {
        let capi = toml::from_str::<toml::Value>(
            r#"[library]
rustflags = "-C opt-level=1"
[library.target.foo]
rustflags = "-C debuginfo=1"
[library.target.bar]
rustflags = "-C opt-level=3"
"#,
        )
        .unwrap();
        let library = resolve_library_config(
            "foo",
            &Version::new(1, 2, 3),
            &test_rustc_target(),
            Some(&capi),
        )
        .unwrap();
        assert_eq!(
            library.rustflags,
            ["-C", "opt-level=1", "-C", "debuginfo=1"]
        );
    }

    #[test]
    fn malformed_library_settings_report_the_field() {
        for (input, field) in [
            ("library = false", "library"),
            ("library.name = 42", "library.name"),
            ("library.version = 1", "library.version"),
            ("library.install_subdir = 1", "library.install_subdir"),
            ("library.versioning = 'false'", "library.versioning"),
            ("library.plugin = 1", "library.plugin"),
            ("library.import_library = 0", "library.import_library"),
            ("library.rustflags = true", "library.rustflags"),
            ("library.target = true", "library.target"),
            ("library.target.foo = true", "library.target.foo"),
            (
                "library.target.foo.rustflags = 1",
                "library.target.foo.rustflags",
            ),
            ("library.version = 'oops'", "library.version"),
            ("library.target.'cfg(' = {}", "library.target.cfg("),
        ] {
            let capi: toml::Value = toml::from_str(input).unwrap();
            let error = resolve_library_config(
                "foo",
                &Version::new(1, 2, 3),
                &test_rustc_target(),
                Some(&capi),
            )
            .unwrap_err();
            assert!(error.to_string().contains(field), "{input}: {error}");
        }
    }

    #[test]
    fn manifest_plugin_resolution_precedence() {
        let table = |s: &str| toml::from_str::<toml::Value>(s).unwrap();
        let target = target::Target {
            is_target_overridden: false,
            arch: "x86_64".into(),
            os: "linux".into(),
            env: "gnu".into(),
            cfg: Vec::new(),
            target: None,
        };
        let version = Version::parse("1.2.3").unwrap();
        let resolve_header = |capi: &toml::Value, plugin: bool| {
            let ParsedHeaderConfig {
                mut header,
                enabled_explicit,
            } = parse_header_config("foo", Some(capi)).unwrap();
            apply_plugin_header_policy(&mut header, enabled_explicit, plugin);
            header
        };

        let capi = table(
            r#"[library]
plugin = true
install_subdir = "security"
"#,
        );
        let library = resolve_library_config("foo", &version, &target, Some(&capi)).unwrap();
        assert!(library.plugin);
        assert!(!library.versioning);
        assert!(!library.import_library);
        assert_eq!(library.install_subdir.as_deref(), Some("security"));
        assert!(!resolve_header(&capi, library.plugin).enabled);

        let explicit_header = table(
            r#"[header]
enabled = true
[library]
plugin = true
install_subdir = "security"
"#,
        );
        assert!(resolve_header(&explicit_header, true).enabled);

        let bad = table(
            r#"[library]
plugin = true
install_subdir = "security"
versioning = true
"#,
        );
        assert!(resolve_library_config("foo", &version, &target, Some(&bad)).is_err());
    }

    #[test]
    fn manifest_header_errors_precede_plugin_validation() {
        let dir = std::env::temp_dir().join(format!(
            "cargo-c-manifest-precedence-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let manifest_path = dir.join("Cargo.toml");
        std::fs::write(
            &manifest_path,
            r#"[package]
name = "precedence"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["staticlib"]

[package.metadata.capi.header]
enabled = "invalid"

[package.metadata.capi.library]
plugin = true
"#,
        )
        .unwrap();
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();

        let gctx = GlobalContext::default().unwrap();
        let source_id = cargo::workspace::SourceId::for_path(&dir).unwrap();
        let package = cargo::ops::read_package(&manifest_path, source_id, &gctx).unwrap();
        let result = load_manifest_capi_config(&package, &test_rustc_target());
        std::fs::remove_dir_all(&dir).unwrap();

        let error = result.unwrap_err().to_string();
        assert!(error.contains("expected a boolean"), "{error}");
        assert!(!error.contains("install_subdir"), "{error}");
    }

    #[test]
    fn manifest_android_disables_versioning() {
        let target = target::Target {
            is_target_overridden: false,
            arch: "aarch64".into(),
            os: "android".into(),
            env: String::new(),
            cfg: Vec::new(),
            target: None,
        };
        let capi = toml::from_str::<toml::Value>("[library]\nversioning = true\n").unwrap();
        let library = resolve_library_config(
            "foo",
            &Version::parse("1.2.3").unwrap(),
            &target,
            Some(&capi),
        )
        .unwrap();
        assert!(!library.versioning);
        assert!(library.import_library);

        let plugin = toml::from_str::<toml::Value>(
            "[library]\nplugin = true\ninstall_subdir = \"security\"\nversioning = true\n",
        )
        .unwrap();
        let error = resolve_library_config(
            "foo",
            &Version::parse("1.2.3").unwrap(),
            &target,
            Some(&plugin),
        )
        .unwrap_err();
        assert!(error.to_string().contains("cannot be combined"));
    }

    #[test]
    fn plugin_mode_requires_install_subdir() {
        let err = validate_plugin_mode(true, None, false).unwrap_err();
        assert!(err.to_string().contains("install_subdir"));
        let err = validate_plugin_mode(true, Some(""), false).unwrap_err();
        assert!(err.to_string().contains("install_subdir"));
        validate_plugin_mode(true, Some("security"), false).unwrap();
        validate_plugin_mode(false, None, true).unwrap();
    }

    #[test]
    fn plugin_mode_rejects_versioning() {
        let err = validate_plugin_mode(true, Some("security"), true).unwrap_err();
        assert!(err.to_string().contains("versioning"));
    }

    #[test]
    pub fn test_semver_zero_zero_zero() {
        let library = make_test_library_config("0.0.0");
        let sover = library.sover();
        assert_eq!(sover, "0.0.0");
    }

    #[test]
    pub fn test_semver_zero_one_zero() {
        let library = make_test_library_config("0.1.0");
        let sover = library.sover();
        assert_eq!(sover, "0.1");
    }

    #[test]
    pub fn test_semver_one_zero_zero() {
        let library = make_test_library_config("1.0.0");
        let sover = library.sover();
        assert_eq!(sover, "1");
    }

    #[test]
    pub fn text_one_fixed_zero_zero_zero() {
        let mut library = make_test_library_config("0.0.0");
        library.version_suffix_components = Some(VersionSuffix::Major);
        let sover = library.sover();
        assert_eq!(sover, "0");
    }

    #[test]
    pub fn text_two_fixed_one_zero_zero() {
        let mut library = make_test_library_config("1.0.0");
        library.version_suffix_components = Some(VersionSuffix::MajorMinor);
        let sover = library.sover();
        assert_eq!(sover, "1.0");
    }

    #[test]
    pub fn text_three_fixed_one_zero_zero() {
        let mut library = make_test_library_config("1.0.0");
        library.version_suffix_components = Some(VersionSuffix::MajorMinorPatch);
        let sover = library.sover();
        assert_eq!(sover, "1.0.0");
    }

    #[test]
    pub fn test_lib_listing() {
        let libs_osx = "-lSystem -lc -lm";
        let libs_linux = "-lgcc_s -lutil -lrt -lpthread -lm -ldl -lc";
        let libs_hurd = "-lgcc_s -lutil -lrt -lpthread -lm -ldl -lc";
        let libs_msvc = "kernel32.lib advapi32.lib kernel32.lib ntdll.lib userenv.lib ws2_32.lib kernel32.lib ws2_32.lib kernel32.lib msvcrt.lib /defaultlib:msvcrt";
        let libs_mingw = "-lkernel32 -ladvapi32 -lkernel32 -lntdll -luserenv -lws2_32 -lkernel32 -lws2_32 -lkernel32";

        let target_osx = target::Target::new(Some("x86_64-apple-darwin"), false).unwrap();
        let target_linux = target::Target::new(Some("x86_64-unknown-linux-gnu"), false).unwrap();
        let target_hurd = target::Target::new(Some("x86_64-unknown-hurd-gnu"), false).unwrap();
        let target_msvc = target::Target::new(Some("x86_64-pc-windows-msvc"), false).unwrap();
        let target_mingw = target::Target::new(Some("x86_64-pc-windows-gnu"), false).unwrap();

        assert_eq!(static_libraries(libs_osx, &target_osx), "-lSystem -lc -lm");
        assert_eq!(
            static_libraries(libs_linux, &target_linux),
            "-lgcc_s -lutil -lrt -lpthread -lm -ldl -lc"
        );
        assert_eq!(
            static_libraries(libs_hurd, &target_hurd),
            "-lgcc_s -lutil -lrt -lpthread -lm -ldl -lc"
        );
        assert_eq!(
            static_libraries(libs_msvc, &target_msvc),
            "-lkernel32 -ladvapi32 -lkernel32 -lntdll -luserenv -lws2_32 -lkernel32 -lws2_32 -lkernel32 -lmsvcrt"
        );
        assert_eq!(
            static_libraries(libs_mingw, &target_mingw),
            "-lkernel32 -ladvapi32 -lkernel32 -lntdll -luserenv -lws2_32 -lkernel32 -lws2_32 -lkernel32"
        );
    }

    #[test]
    fn prefer_dynamic_flag_forms() {
        let flags = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();

        assert_eq!(prefer_dynamic_from_flags(&[]), None);
        assert_eq!(
            prefer_dynamic_from_flags(&flags(&["-C", "opt-level=2"])),
            None
        );
        assert_eq!(
            prefer_dynamic_from_flags(&flags(&["-C", "prefer-dynamic"])),
            Some(true)
        );
        assert_eq!(
            prefer_dynamic_from_flags(&flags(&["-Cprefer-dynamic=yes"])),
            Some(true)
        );
        assert_eq!(
            prefer_dynamic_from_flags(&flags(&["-C", "prefer-dynamic=no"])),
            Some(false)
        );
        assert_eq!(
            prefer_dynamic_from_flags(&flags(&["--codegen", "prefer-dynamic=off"])),
            Some(false)
        );
        // rustc honours the last occurrence.
        assert_eq!(
            prefer_dynamic_from_flags(&flags(&[
                "-C",
                "prefer-dynamic=yes",
                "-C",
                "prefer-dynamic=no"
            ])),
            Some(false)
        );
        assert_eq!(
            prefer_dynamic_from_flags(&flags(&["-Cprefer-dynamic=no", "-Cprefer-dynamic=on"])),
            Some(true)
        );
    }

    #[test]
    fn dynamic_stdlib_decision_cli_override_and_warnings() {
        let flags = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let mut decision = DynamicStdlibDecision::new(Some(false));
        let id = test_package_id("root");

        assert!(!decision.observe(
            id.clone(),
            &flags(&["-Cprefer-dynamic=yes", "-Cpanic=abort"])
        ));
        assert_eq!(decision.first_detected, Some(true));
        assert!(!decision.enabled_for(&id));
        assert!(!decision.any_enabled());

        let warnings = decision.warnings(
            LibraryTypes {
                staticlib: true,
                cdylib: true,
                rlib: false,
            },
            true,
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("--prefer-dynamic=false overrides the value `true`"));
    }

    #[test]
    fn dynamic_stdlib_decision_reports_conflicting_roots() {
        let flags = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let library_types = LibraryTypes {
            staticlib: false,
            cdylib: true,
            rlib: false,
        };
        let first_id = test_package_id("first");
        let second_id = test_package_id("second");
        let mut decision = DynamicStdlibDecision::new(None);

        assert!(decision.observe(first_id.clone(), &flags(&["-Cprefer-dynamic=yes"])));
        assert!(!decision.observe(second_id.clone(), &flags(&["-Cprefer-dynamic=no"])));
        assert!(decision.conflicting_roots);
        assert!(decision.enabled_for(&first_id));
        assert!(!decision.enabled_for(&second_id));
        assert!(decision.any_enabled());
        let warnings = decision.warnings(library_types, false);
        let conflict = warnings
            .iter()
            .find(|warning| warning.contains("conflicting"))
            .unwrap();
        assert!(conflict.contains("each package uses its own effective rustflags"));
        assert!(!conflict.contains("first root"));

        let mut overridden = DynamicStdlibDecision::new(Some(false));
        assert!(!overridden.observe(first_id.clone(), &flags(&["-Cprefer-dynamic=yes"])));
        assert!(!overridden.observe(second_id.clone(), &flags(&["-Cprefer-dynamic=no"])));
        assert!(!overridden.enabled_for(&first_id));
        assert!(!overridden.enabled_for(&second_id));
        assert!(!overridden.any_enabled());
        let warnings = overridden.warnings(library_types, false);
        let conflict = warnings
            .iter()
            .find(|warning| warning.contains("conflicting"))
            .unwrap();
        assert!(conflict.contains("--prefer-dynamic=false overrides them for deployment"));
        assert!(!conflict.contains("first root"));
    }

    #[test]
    fn dynamic_stdlib_decision_reports_incompatibilities() {
        let flags = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let mut decision = DynamicStdlibDecision::new(None);

        assert!(decision.observe(
            test_package_id("root"),
            &flags(&["-C", "prefer-dynamic", "-Cpanic=abort"])
        ));
        let warnings = decision.warnings(
            LibraryTypes {
                staticlib: true,
                cdylib: false,
                rlib: false,
            },
            true,
        );
        assert_eq!(warnings.len(), 4);
        assert!(warnings
            .iter()
            .any(|w| w.contains("no effect on a staticlib")));
        assert!(warnings.iter().any(|w| w.contains("--crt-static")));
        assert!(warnings.iter().any(|w| w.contains("panic=abort")));
        assert!(warnings
            .iter()
            .any(|w| w.contains("cannot find a dynamic Rust standard library")));
    }

    #[test]
    fn panic_abort_from_flags_detects_last_value() {
        let flags = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();

        assert!(!panic_abort_from_flags(&[]));
        assert!(panic_abort_from_flags(&flags(&["-Cpanic=abort"])));
        assert!(panic_abort_from_flags(&flags(&[
            "-C",
            "panic=unwind",
            "-Cpanic=abort"
        ])));
        assert!(!panic_abort_from_flags(&flags(&[
            "-Cpanic=abort",
            "-Cpanic=unwind"
        ])));
    }

    #[test]
    fn dyld_shared_cache_opt_out() {
        assert!(needs_dyld_shared_cache_opt_out("macos", true));
        assert!(needs_dyld_shared_cache_opt_out("ios", true));
        assert!(!needs_dyld_shared_cache_opt_out("macos", false));
        assert!(!needs_dyld_shared_cache_opt_out("linux", true));
    }

    #[test]
    fn dynamic_stdlib_link_flags() {
        assert_eq!(
            dynamic_stdlib_link_flag(Path::new("/sysroot/lib/libstd-2fc6c8dbabe022e9.so")),
            "-l:libstd-2fc6c8dbabe022e9.so"
        );
        assert_eq!(
            dynamic_stdlib_link_flag(Path::new("/sysroot/lib/libstd-2fc6c8dbabe022e9.dylib")),
            "-lstd-2fc6c8dbabe022e9"
        );
        assert_eq!(
            dynamic_stdlib_link_flag(Path::new("/sysroot/lib/libstd-68a98b1e3aff2557.dll.a")),
            "-lstd-68a98b1e3aff2557"
        );
        assert_eq!(
            dynamic_stdlib_link_flag(Path::new("/sysroot/lib/std-389636fd4dca543a.dll.lib")),
            "-lstd-389636fd4dca543a.dll"
        );
    }

    #[test]
    fn find_dynamic_stdlib_dylib() {
        let dir = std::env::temp_dir().join(format!("cargo-c-stdlib-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let stdlib = dir.join("libstd-deadbeef.so");
        for (name, contents) in [
            ("libstd-deadbeef.so", b""),
            ("libstd-deadbeef.rlib", b""),
            ("libstd_detect-deadbeef.so", b""),
        ] {
            std::fs::write(dir.join(name), contents).unwrap();
        }

        let found = dynamic_stdlib_in(&dir);
        assert_eq!(found.library, Some(stdlib));
        assert_eq!(found.dll, None);
        assert_eq!(found.pdb, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn find_dynamic_stdlib_windows_gnu() {
        let dir =
            std::env::temp_dir().join(format!("cargo-c-stdlib-test-win-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        for name in [
            "libstd-68a98b1e3aff2557.dll.a",
            "std-68a98b1e3aff2557.dll",
            "libstd-68a98b1e3aff2557.rlib",
            "std-deadbeef.dll",
        ] {
            std::fs::write(dir.join(name), b"").unwrap();
        }

        let found = dynamic_stdlib_in(&dir);
        assert_eq!(
            found.library,
            Some(dir.join("libstd-68a98b1e3aff2557.dll.a"))
        );
        assert_eq!(found.dll, Some(dir.join("std-68a98b1e3aff2557.dll")));
        assert_eq!(found.pdb, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn find_dynamic_stdlib_windows_msvc() {
        let dir =
            std::env::temp_dir().join(format!("cargo-c-stdlib-test-msvc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        for name in [
            "std-389636fd4dca543a.dll.lib",
            "std-389636fd4dca543a.dll",
            "std-389636fd4dca543a.pdb",
            "std-389636fd4dca543a.rlib",
            "std-deadbeef.dll",
        ] {
            std::fs::write(dir.join(name), b"").unwrap();
        }

        let found = dynamic_stdlib_in(&dir);
        assert_eq!(
            found.library,
            Some(dir.join("std-389636fd4dca543a.dll.lib"))
        );
        assert_eq!(found.dll, Some(dir.join("std-389636fd4dca543a.dll")));
        assert_eq!(found.pdb, Some(dir.join("std-389636fd4dca543a.pdb")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
