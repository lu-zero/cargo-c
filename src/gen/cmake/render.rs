use super::config::install_dir;
use super::syntax::{comment_text, escape, forward_slashes, normalize};
use super::{CMakeConfig, SharedLibrary, StaticLibrary};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The dependency lookups and interface targets a configuration needs,
/// computed once so emission and link properties cannot disagree.
struct LookupPlan<'a> {
    shared_public: &'a [String],
    all: Option<Vec<String>>,
    private_compile: Option<&'a [String]>,
    static_requires: bool,
}

impl<'a> LookupPlan<'a> {
    fn new(config: &'a CMakeConfig) -> Self {
        let shared_public = if config.shared.is_some() {
            config.requires.as_slice()
        } else {
            &[]
        };
        let private_compile = if config.shared.is_some() && !config.requires_private.is_empty() {
            Some(config.requires_private.as_slice())
        } else {
            None
        };
        let any_modules = !config.requires.is_empty() || !config.requires_private.is_empty();
        let all = if any_modules && (config.static_lib.is_some() || private_compile.is_some()) {
            Some(
                config
                    .requires
                    .iter()
                    .chain(&config.requires_private)
                    .cloned()
                    .collect(),
            )
        } else {
            None
        };
        let static_requires = config.static_lib.is_some() && all.is_some();

        Self {
            shared_public,
            all,
            private_compile,
            static_requires,
        }
    }
}

const PREFIX_VARIABLE: &str = "_cargo_c_import_prefix";

impl CMakeConfig {
    /// Directory the configuration files are installed into.
    pub fn install_dir(&self) -> PathBuf {
        install_dir(&self.libdir, &self.name)
    }

    /// `<namespace>::<target>`, the target a consumer links.
    pub fn target_name(&self) -> String {
        format!("{}::{}", self.namespace, self.target)
    }

    /// Reject CMake generator expressions in values that are meant to be
    /// literal. CMake evaluates them after quoted-argument unescaping, so
    /// `escape` alone cannot neutralize them in target properties.
    pub(crate) fn validate(&self) -> Result<(), String> {
        fn check(field: &str, value: &str) -> Result<(), String> {
            if value.contains("$<") {
                Err(format!(
                    "{field}: CMake generator expressions ($<...>) are not supported in literal values"
                ))
            } else {
                Ok(())
            }
        }

        check("cmake.name", &self.name)?;
        check("cmake.namespace", &self.namespace)?;
        check("cmake.target", &self.target)?;
        check("pkg_config.version", &self.version)?;
        for (field, path) in [
            ("prefix", &self.prefix),
            ("libdir", &self.libdir),
            ("library_dir", &self.library_dir),
            ("bindir", &self.bindir),
            ("includedir_root", &self.includedir_root),
        ] {
            check(field, &path.to_string_lossy())?;
        }
        if let Some(includedir) = &self.includedir {
            check("includedir", &includedir.to_string_lossy())?;
        }
        if let Some(flags) = &self.compile_flags {
            check("pkg_config.cflags", flags)?;
        }
        for (field, modules) in [
            ("pkg_config.requires", &self.requires),
            ("pkg_config.requires_private", &self.requires_private),
        ] {
            for module in modules {
                check(field, module)?;
            }
        }
        if let Some(stdlib) = &self.stdlib {
            check("stdlib", stdlib)?;
        }
        match &self.shared {
            Some(SharedLibrary::Unix { file, soname }) => {
                check("shared library file", file)?;
                if let Some(soname) = soname {
                    check("shared library soname", soname)?;
                }
            }
            Some(SharedLibrary::Windows {
                dll,
                import_library,
            }) => {
                check("shared library DLL", dll)?;
                check("shared library import library", import_library)?;
            }
            None => {}
        }
        if let Some(static_lib) = &self.static_lib {
            check("static library file", &static_lib.file)?;
            for library in &static_lib.link_libraries {
                check("static library link item", library)?;
            }
        }
        Ok(())
    }

    /// A path as the configuration file writes it: relative to the computed
    /// prefix when it lies under the prefix, so the installed tree can move,
    /// absolute otherwise.
    fn path(&self, path: &Path) -> String {
        let path = normalize(path);
        match path.strip_prefix(normalize(&self.prefix)) {
            Ok(rest) if rest.as_os_str().is_empty() => format!("${{{PREFIX_VARIABLE}}}"),
            Ok(rest) => format!("${{{PREFIX_VARIABLE}}}/{}", escape(&forward_slashes(rest))),
            Err(_) => escape(&forward_slashes(&path)),
        }
    }

    fn prefix_line(&self) -> String {
        match normalize(&self.install_dir()).strip_prefix(normalize(&self.prefix)) {
            Ok(rest) => {
                let up = vec![".."; rest.components().count()].join("/");
                format!(
                    "get_filename_component({PREFIX_VARIABLE} \"${{CMAKE_CURRENT_LIST_DIR}}/{up}\" ABSOLUTE)\n"
                )
            }
            Err(_) => format!(
                "set({PREFIX_VARIABLE} \"{}\")\n",
                escape(&forward_slashes(&self.prefix))
            ),
        }
    }

    fn interface_properties(&self, out: &mut String) {
        if let Some(includedir) = &self.includedir {
            let _ = writeln!(
                out,
                "    INTERFACE_INCLUDE_DIRECTORIES \"{}\"",
                self.path(includedir)
            );
        }
        // One `SHELL:` group: CMake splits it with shell rules, as pkg-config
        // splits Cflags, and never de-duplicates inside it, so a repeated
        // option keeps its argument (`-include a.h -include b.h`).
        if let Some(flags) = self
            .compile_flags
            .as_deref()
            .filter(|f| !f.trim().is_empty())
        {
            let _ = writeln!(
                out,
                "    INTERFACE_COMPILE_OPTIONS \"SHELL:{}\"",
                self.expand_pc_variables(&escape(flags.trim()))
            );
        }
    }

    /// The escaped flags with the variables the pkg-config file defines
    /// (`prefix`, `exec_prefix`, `libdir`, `includedir`) replaced by the
    /// installation paths, as pkg-config expands them; other references stay
    /// literal.
    fn expand_pc_variables(&self, escaped: &str) -> String {
        [
            ("exec_prefix", &self.prefix),
            ("prefix", &self.prefix),
            ("libdir", &self.libdir),
            ("includedir", &self.includedir_root),
        ]
        .into_iter()
        .fold(escaped.to_owned(), |text, (name, path)| {
            text.replace(&format!("\\${{{name}}}"), &self.path(path))
        })
    }

    /// `_cargo_c_<name>_<kind>`, the name of a dependency lookup. Encode
    /// every non-alphanumeric UTF-8 byte so distinct package names cannot
    /// collapse to the same CMake target or variable prefix.
    pub(super) fn lookup_name(&self, kind: &str) -> String {
        let mut name = String::with_capacity(self.name.len());
        for byte in self.name.bytes() {
            if byte.is_ascii_alphanumeric() {
                name.push(char::from(byte));
            } else {
                let _ = write!(name, "_{byte:02x}");
            }
        }
        format!("_cargo_c_{name}_{kind}")
    }

    /// One `pkg_check_modules` call over module specifications; a module not
    /// found makes an optional `find_package` end not found instead of
    /// failing the configuration.
    fn lookup(&self, out: &mut String, prefix: &str, imported: bool, modules: &[String]) {
        // FindPkgConfig has no `!=`: such a module is looked up without the
        // constraint and its excluded version refused afterwards.
        let mut exclusions: Vec<(&str, &str)> = Vec::new();
        let specs: Vec<String> = modules
            .iter()
            .map(|module| {
                let name = match module.split_once("!=") {
                    Some((name, version)) => {
                        exclusions.push((name, version));
                        name
                    }
                    None => module.as_str(),
                };
                format!("\"{}\"", escape(name))
            })
            .collect();
        let imported = if imported { " IMPORTED_TARGET" } else { "" };
        let _ = writeln!(
            out,
            "pkg_check_modules({prefix} ${{_cargo_c_find_args}}{imported} {})",
            specs.join(" ")
        );
        let _ = writeln!(out, "if(NOT {prefix}_FOUND)");
        Self::not_found(
            out,
            &format!("pkg-config modules not found: {}", modules.join(", ")),
        );
        let _ = writeln!(out, "endif()");
        for (index, (name, version)) in exclusions.into_iter().enumerate() {
            // `!= v` is `< v` or `> v`, both of which pkg-config compares
            // itself with its own version ordering.
            let check = format!("{prefix}_excluded{index}");
            let (name_text, version_text) = (escape(name), escape(version));
            let _ = writeln!(
                out,
                "pkg_check_modules({check}_below QUIET \"{name_text}<{version_text}\")"
            );
            let _ = writeln!(
                out,
                "pkg_check_modules({check}_above QUIET \"{name_text}>{version_text}\")"
            );
            let _ = writeln!(
                out,
                "if(NOT {check}_below_FOUND AND NOT {check}_above_FOUND)"
            );
            Self::not_found(
                out,
                &format!("{name} {version} is excluded by {name} != {version}"),
            );
            let _ = writeln!(out, "endif()");
        }
    }

    /// The body that ends the configuration with the package not found;
    /// `find_package` itself fails when the lookup was `REQUIRED`.
    fn not_found(out: &mut String, message: &str) {
        let _ = writeln!(out, "  set(${{CMAKE_FIND_PACKAGE_NAME}}_FOUND FALSE)");
        let _ = writeln!(
            out,
            "  set(${{CMAKE_FIND_PACKAGE_NAME}}_NOT_FOUND_MESSAGE \"{}\")",
            escape(message)
        );
        let _ = writeln!(out, "  unset(_cargo_c_find_args)");
        let _ = writeln!(out, "  unset({PREFIX_VARIABLE})");
        let _ = writeln!(out, "  return()");
    }

    /// Finds the declared pkg-config dependencies through `FindPkgConfig`,
    /// with the enclosing `find_package`'s `REQUIRED` and `QUIET`: the public
    /// modules as an imported target for the shared library, and every
    /// module's `--static` metadata as an interface target for the static one.
    fn requires_lines(&self, out: &mut String, plan: &LookupPlan) {
        if plan.shared_public.is_empty() && plan.all.is_none() {
            return;
        }
        let _ = writeln!(out, "include(CMakeFindDependencyMacro)");
        let _ = writeln!(out, "find_dependency(PkgConfig)");
        out.push_str(
            r#"if(NOT COMMAND _cargo_c_group_compile_options)
  function(_cargo_c_group_compile_options target flags_var)
    set(_cargo_c_grouped "")
    foreach(_cargo_c_item IN LISTS ${flags_var})
      if(NOT _cargo_c_item STREQUAL "")
        set(_cargo_c_quoted "${_cargo_c_item}")
        string(REPLACE "\\" "\\\\" _cargo_c_quoted "${_cargo_c_quoted}")
        string(REPLACE "\"" "\\\"" _cargo_c_quoted "${_cargo_c_quoted}")
        string(REPLACE ";" "\\;" _cargo_c_quoted "${_cargo_c_quoted}")
        string(APPEND _cargo_c_grouped " \"${_cargo_c_quoted}\"")
      endif()
    endforeach()
    if(_cargo_c_grouped)
      set_property(TARGET ${target} PROPERTY INTERFACE_COMPILE_OPTIONS "SHELL:${_cargo_c_grouped}")
    else()
      set_property(TARGET ${target} PROPERTY INTERFACE_COMPILE_OPTIONS "")
    endif()
  endfunction()
endif()
"#,
        );
        let _ = writeln!(out, "set(_cargo_c_find_args)");
        let _ = writeln!(out, "if(${{CMAKE_FIND_PACKAGE_NAME}}_FIND_REQUIRED)");
        let _ = writeln!(out, "  list(APPEND _cargo_c_find_args REQUIRED)\nendif()");
        let _ = writeln!(out, "if(${{CMAKE_FIND_PACKAGE_NAME}}_FIND_QUIETLY)");
        let _ = writeln!(out, "  list(APPEND _cargo_c_find_args QUIET)\nendif()");
        if !plan.shared_public.is_empty() {
            let prefix = self.lookup_name("requires");
            self.lookup(out, &prefix, true, plan.shared_public);
            let target = format!("PkgConfig::{prefix}");
            let flags = format!("{prefix}_CFLAGS_OTHER");
            let _ = writeln!(out, "_cargo_c_group_compile_options({target} {flags})");
        }
        if let Some(all) = &plan.all {
            let prefix = self.lookup_name("all");
            self.lookup(out, &prefix, false, all);
            if let Some(private) = plan.private_compile {
                // Public modules already come through their imported target.
                // Look up the private modules separately so their compile
                // requirements do not repeat the public options.
                let private_prefix = self.lookup_name("private");
                self.lookup(out, &private_prefix, false, private);
                // Compile requirements only; the libraries stay static-only.
                let target = self.lookup_name("private_compile");
                let _ = writeln!(out, "if(NOT TARGET {target})");
                let _ = writeln!(out, "  add_library({target} INTERFACE IMPORTED)");
                let _ = writeln!(out, "  set_target_properties({target} PROPERTIES");
                let _ = writeln!(
                    out,
                    "    INTERFACE_INCLUDE_DIRECTORIES \"${{{private_prefix}_INCLUDE_DIRS}}\""
                );
                let _ = writeln!(out, "  )\nendif()");
                let flags = format!("{private_prefix}_CFLAGS_OTHER");
                let _ = writeln!(out, "_cargo_c_group_compile_options({target} {flags})");
            }
            if plan.static_requires {
                // `-framework X` arrives as two list items; a lone `X` would
                // become `-lX`, so the pair is joined into one link item.
                // The metadata's own -L directories, where a -l library is
                // looked up as the linker would; a library found there is
                // linked by full path, so CMake puts its directory on the
                // run path. Others use bare names so CMake selects the
                // platform's link syntax; raw -L is retained off MSVC.
                let _ = writeln!(out, "set(_cargo_c_dirs)");
                let _ = writeln!(
                    out,
                    "foreach(_cargo_c_item IN LISTS {prefix}_STATIC_LDFLAGS)"
                );
                let _ = writeln!(out, "  if(_cargo_c_item MATCHES \"^-L(.+)$\")");
                let _ = writeln!(out, "    list(APPEND _cargo_c_dirs \"${{CMAKE_MATCH_1}}\")");
                let _ = writeln!(out, "  endif()\nendforeach()");
                let _ = writeln!(out, "set(_cargo_c_link)");
                let _ = writeln!(out, "set(_cargo_c_framework FALSE)");
                let _ = writeln!(
                    out,
                    "foreach(_cargo_c_item IN LISTS {prefix}_STATIC_LDFLAGS)"
                );
                let _ = writeln!(out, "  if(_cargo_c_framework)");
                let _ = writeln!(
                    out,
                    "    list(APPEND _cargo_c_link \"-framework ${{_cargo_c_item}}\")"
                );
                let _ = writeln!(out, "    set(_cargo_c_framework FALSE)");
                let _ = writeln!(out, "  elseif(_cargo_c_item STREQUAL \"-framework\")");
                let _ = writeln!(out, "    set(_cargo_c_framework TRUE)");
                let lib = self.lookup_name("lib");
                let _ = writeln!(out, "  elseif(_cargo_c_item MATCHES \"^-L(.+)$\")");
                let _ = writeln!(out, "    if(NOT MSVC)");
                let _ = writeln!(
                    out,
                    "      list(APPEND _cargo_c_link \"${{_cargo_c_item}}\")"
                );
                let _ = writeln!(out, "    endif()");
                let _ = writeln!(out, "  elseif(_cargo_c_item MATCHES \"^-l:(.+)$\")");
                let _ = writeln!(out, "    set(_cargo_c_name \"${{CMAKE_MATCH_1}}\")");
                let _ = writeln!(out, "    if(MSVC)");
                let _ = writeln!(
                    out,
                    "      list(APPEND _cargo_c_link \"${{_cargo_c_name}}\")"
                );
                let _ = writeln!(out, "    else()");
                let _ = writeln!(
                    out,
                    "      list(APPEND _cargo_c_link \"${{_cargo_c_item}}\")"
                );
                let _ = writeln!(out, "    endif()");
                let _ = writeln!(out, "  elseif(_cargo_c_item MATCHES \"^-l([^:].*)$\")");
                let _ = writeln!(out, "    set(_cargo_c_name \"${{CMAKE_MATCH_1}}\")");
                let _ = writeln!(out, "    unset({lib}_${{_cargo_c_name}} CACHE)");
                let _ = writeln!(out, "    if(_cargo_c_dirs)");
                let _ = writeln!(
                    out,
                    "      find_library({lib}_${{_cargo_c_name}} NAMES \"${{_cargo_c_name}}\" PATHS ${{_cargo_c_dirs}} NO_DEFAULT_PATH)"
                );
                let _ = writeln!(out, "      mark_as_advanced({lib}_${{_cargo_c_name}})");
                let _ = writeln!(out, "    endif()");
                let _ = writeln!(out, "    if({lib}_${{_cargo_c_name}})");
                let _ = writeln!(
                    out,
                    "      list(APPEND _cargo_c_link \"${{{lib}_${{_cargo_c_name}}}}\")"
                );
                let _ = writeln!(out, "    else()");
                let _ = writeln!(
                    out,
                    "      list(APPEND _cargo_c_link \"${{_cargo_c_name}}\")"
                );
                let _ = writeln!(out, "    endif()");
                let _ = writeln!(out, "  else()");
                let _ = writeln!(out, "    list(APPEND _cargo_c_link \"${{_cargo_c_item}}\")");
                let _ = writeln!(out, "  endif()\nendforeach()");
                let target = self.lookup_name("static_requires");
                let _ = writeln!(out, "if(NOT TARGET {target})");
                let _ = writeln!(out, "  add_library({target} INTERFACE IMPORTED)");
                let _ = writeln!(out, "  set_target_properties({target} PROPERTIES");
                let _ = writeln!(
                    out,
                    "    INTERFACE_INCLUDE_DIRECTORIES \"${{{prefix}_STATIC_INCLUDE_DIRS}}\""
                );
                let _ = writeln!(out, "    INTERFACE_LINK_LIBRARIES \"${{_cargo_c_link}}\"");
                let _ = writeln!(out, "  )\nendif()");
                let flags = format!("{prefix}_STATIC_CFLAGS_OTHER");
                let _ = writeln!(out, "_cargo_c_group_compile_options({target} {flags})");
                let _ = writeln!(out, "unset(_cargo_c_link)\nunset(_cargo_c_framework)");
                let _ = writeln!(out, "unset(_cargo_c_dirs)\nunset(_cargo_c_name)");
                let _ = writeln!(out, "unset(_cargo_c_item)");
            }
        }
        let _ = writeln!(out, "unset(_cargo_c_find_args)\n");
    }

    fn shared_target(
        &self,
        out: &mut String,
        target: &str,
        shared: &SharedLibrary,
        plan: &LookupPlan,
    ) {
        let _ = writeln!(out, "if(NOT TARGET {target})");
        let _ = writeln!(out, "  add_library({target} SHARED IMPORTED)");
        let _ = writeln!(out, "  set_target_properties({target} PROPERTIES");
        self.interface_properties(out);
        match shared {
            SharedLibrary::Unix { file, soname } => {
                let _ = writeln!(
                    out,
                    "    IMPORTED_LOCATION \"{}\"",
                    self.path(&self.library_dir.join(file))
                );
                match soname {
                    Some(soname) => {
                        let _ = writeln!(out, "    IMPORTED_SONAME \"{}\"", escape(soname));
                    }
                    None => {
                        let _ = writeln!(out, "    IMPORTED_NO_SONAME TRUE");
                    }
                }
            }
            SharedLibrary::Windows {
                dll,
                import_library,
            } => {
                let _ = writeln!(
                    out,
                    "    IMPORTED_LOCATION \"{}\"",
                    self.path(&self.bindir.join(dll))
                );
                let _ = writeln!(
                    out,
                    "    IMPORTED_IMPLIB \"{}\"",
                    self.path(&self.library_dir.join(import_library))
                );
            }
        }
        self.link_libraries_property(out, &[], false, plan);
        let _ = writeln!(out, "  )");
        let _ = writeln!(out, "endif()");
    }

    /// `INTERFACE_LINK_LIBRARIES`: the native libraries, the declared
    /// pkg-config dependencies (the private ones for the static library
    /// only), then the deployed dynamic stdlib, which lies in libdir even when
    /// the library itself is in an `install_subdir`.
    fn link_libraries_property(
        &self,
        out: &mut String,
        natives: &[String],
        is_static: bool,
        plan: &LookupPlan,
    ) {
        let mut items: Vec<String> = natives.iter().map(|l| escape(l)).collect();
        if is_static {
            if plan.static_requires {
                items.push(self.lookup_name("static_requires"));
            }
        } else {
            if !plan.shared_public.is_empty() {
                items.push(format!("PkgConfig::{}", self.lookup_name("requires")));
            }
            if plan.private_compile.is_some() {
                items.push(self.lookup_name("private_compile"));
            }
        }
        if let Some(stdlib) = &self.stdlib {
            items.push(self.path(&self.libdir.join(stdlib)));
        }
        if !items.is_empty() {
            let _ = writeln!(out, "    INTERFACE_LINK_LIBRARIES \"{}\"", items.join(";"));
        }
    }

    fn static_target(
        &self,
        out: &mut String,
        target: &str,
        static_lib: &StaticLibrary,
        plan: &LookupPlan,
    ) {
        let _ = writeln!(out, "if(NOT TARGET {target})");
        let _ = writeln!(out, "  add_library({target} STATIC IMPORTED)");
        let _ = writeln!(out, "  set_target_properties({target} PROPERTIES");
        self.interface_properties(out);
        let _ = writeln!(
            out,
            "    IMPORTED_LOCATION \"{}\"",
            self.path(&self.library_dir.join(&static_lib.file))
        );
        let _ = writeln!(out, "    IMPORTED_LINK_INTERFACE_LANGUAGES \"C\"");
        self.link_libraries_property(out, &static_lib.link_libraries, true, plan);
        let _ = writeln!(out, "  )");
        let _ = writeln!(out, "endif()");
    }

    /// The package configuration file. `<namespace>::<target>` is the shared
    /// library when one is installed, the static one otherwise; with both,
    /// `<namespace>::<target>-static` names the static one.
    pub fn render_config(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "# Generated by cargo-c: CMake package configuration of {} {}.\n",
            comment_text(&self.name),
            comment_text(&self.version)
        );
        let plan = LookupPlan::new(self);
        self.requires_lines(&mut out, &plan);
        out.push_str(&self.prefix_line());
        out.push('\n');

        let target = self.target_name();
        match (&self.shared, &self.static_lib) {
            (Some(shared), Some(static_lib)) => {
                self.shared_target(&mut out, &target, shared, &plan);
                out.push('\n');
                self.static_target(&mut out, &format!("{target}-static"), static_lib, &plan);
            }
            (Some(shared), None) => self.shared_target(&mut out, &target, shared, &plan),
            (None, Some(static_lib)) => self.static_target(&mut out, &target, static_lib, &plan),
            (None, None) => {}
        }

        let _ = writeln!(out, "\nunset({PREFIX_VARIABLE})");
        out
    }

    /// The version file: compatible when the requested version is not newer
    /// and has the same major version (the same minor version below 1.0),
    /// unsuitable for a consumer with a different pointer width. Version
    /// ranges are rejected rather than partially honored.
    pub fn render_version(&self) -> String {
        let mut parts = self.version.split('.');
        let major = parts.next().unwrap_or("0");
        let minor = parts.next().unwrap_or("0");
        let same_line = if major == "0" {
            format!(
                "\"${{PACKAGE_FIND_VERSION_MAJOR}}\" STREQUAL \"0\" AND \"${{PACKAGE_FIND_VERSION_MINOR}}\" STREQUAL \"{}\"",
                escape(minor)
            )
        } else {
            format!(
                "\"${{PACKAGE_FIND_VERSION_MAJOR}}\" STREQUAL \"{}\"",
                escape(major)
            )
        };

        let mut out = String::new();
        let _ = writeln!(
            out,
            "# Generated by cargo-c: CMake package version of {}.\n",
            comment_text(&self.name)
        );
        let _ = writeln!(out, "set(PACKAGE_VERSION \"{}\")\n", escape(&self.version));
        // Dereferences are quoted: an undefined variable must compare as
        // empty, while unquoted `if(VAR STREQUAL ...)` compares its name.
        // CMake version ranges need separate min/max handling; do not
        // silently accept a version outside the requested interval.
        let _ = writeln!(
            out,
            "if(NOT \"${{PACKAGE_FIND_VERSION_RANGE}}\" STREQUAL \"\")"
        );
        let _ = writeln!(out, "  set(PACKAGE_VERSION_COMPATIBLE FALSE)");
        let _ = writeln!(out, "  set(PACKAGE_VERSION_UNSUITABLE TRUE)");
        let _ = writeln!(out, "elseif(\"${{PACKAGE_FIND_VERSION}}\" STREQUAL \"\")");
        let _ = writeln!(out, "  set(PACKAGE_VERSION_COMPATIBLE TRUE)");
        let _ = writeln!(
            out,
            "elseif(PACKAGE_FIND_VERSION VERSION_GREATER PACKAGE_VERSION)"
        );
        let _ = writeln!(out, "  set(PACKAGE_VERSION_COMPATIBLE FALSE)");
        let _ = writeln!(out, "elseif({same_line})");
        let _ = writeln!(out, "  set(PACKAGE_VERSION_COMPATIBLE TRUE)");
        let _ = writeln!(
            out,
            "  if(\"${{PACKAGE_FIND_VERSION}}\" VERSION_EQUAL \"${{PACKAGE_VERSION}}\")"
        );
        let _ = writeln!(out, "    set(PACKAGE_VERSION_EXACT TRUE)");
        let _ = writeln!(out, "  endif()");
        let _ = writeln!(out, "else()");
        let _ = writeln!(out, "  set(PACKAGE_VERSION_COMPATIBLE FALSE)");
        let _ = writeln!(out, "endif()");

        if let Some(bits) = self.pointer_width {
            let bytes = bits / 8;
            let _ = writeln!(out);
            let _ = writeln!(
                out,
                "if(NOT \"${{CMAKE_SIZEOF_VOID_P}}\" STREQUAL \"\" AND NOT \"${{CMAKE_SIZEOF_VOID_P}}\" STREQUAL \"{bytes}\")"
            );
            let _ = writeln!(
                out,
                "  set(PACKAGE_VERSION \"${{PACKAGE_VERSION}} ({bits}bit)\")"
            );
            let _ = writeln!(out, "  set(PACKAGE_VERSION_UNSUITABLE TRUE)");
            let _ = writeln!(out, "endif()");
        }
        out
    }
}
