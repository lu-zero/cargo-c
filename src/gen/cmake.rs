//! CMake package configuration files (`<name>-config.cmake` and
//! `<name>-config-version.cmake`), so that `find_package(<name>)` finds an
//! installed library and links it through an imported target.

use cargo::workspace::Workspace;
use cargo_util::paths::write;

use super::pkg_config::strip_include_path;
use crate::build::{CApiConfig, CMakeCApiConfig};
use crate::build_targets::BuildTargets;
use crate::install::{InstallLayout, InstallPaths, LibType, UnixLibNames};
use crate::target;
use std::fmt::Write as _;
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

/// The module specifications of a pkg-config `Requires` value, as
/// `pkg_check_modules` takes them: commas and whitespace separate modules,
/// and a comparison operator with its version joins the module before it
/// (`glib-2.0 >= 2.56` becomes `glib-2.0>=2.56`). Malformed operator
/// sequences are rejected instead of being silently rewritten.
pub fn module_specs(requires: &str) -> Result<Vec<String>, String> {
    enum Token {
        Word(String),
        Operator(String),
    }

    #[derive(Clone, Copy)]
    enum ParseState {
        StartOrVersion,
        Module,
    }

    let is_operator = |c: char| matches!(c, '<' | '>' | '=' | '!');
    let is_separator = |c: char| c == ',' || c.is_whitespace();
    // Words and operators, whatever whitespace surrounds the operators.
    let mut tokens: Vec<Token> = Vec::new();
    let mut chars = requires.chars().peekable();
    while let Some(&c) = chars.peek() {
        if is_separator(c) {
            chars.next();
        } else {
            let operator = is_operator(c);
            let mut token = String::new();
            while let Some(&c) = chars.peek() {
                if is_separator(c) || is_operator(c) != operator {
                    break;
                }
                token.push(c);
                chars.next();
            }
            tokens.push(if operator {
                Token::Operator(token)
            } else {
                Token::Word(token)
            });
        }
    }
    let mut specs: Vec<String> = Vec::new();
    let mut tokens = tokens.into_iter();
    // An operator is accepted only immediately after a module word, not after
    // a version. This distinction cannot be derived from `specs.last()`.
    let mut state = ParseState::StartOrVersion;
    while let Some(token) = tokens.next() {
        match token {
            Token::Operator(token) => {
                if !matches!(token.as_str(), "=" | "!=" | ">" | "<" | ">=" | "<=") {
                    return Err(format!("unsupported operator {token:?} in {requires:?}"));
                }
                if matches!(state, ParseState::StartOrVersion) {
                    return Err(format!("unexpected operator {token:?} in {requires:?}"));
                }
                match tokens.next() {
                    Some(Token::Word(version)) => {
                        let Some(last_spec) = specs.last_mut() else {
                            return Err(format!("unexpected operator {token:?} in {requires:?}"));
                        };
                        last_spec.push_str(&token);
                        last_spec.push_str(&version);
                        state = ParseState::StartOrVersion;
                    }
                    Some(Token::Operator(next)) => {
                        return Err(format!(
                            "operator {token:?} is followed by operator {next:?} in {requires:?}"
                        ));
                    }
                    None => {
                        return Err(format!("operator {token:?} has no version in {requires:?}"));
                    }
                }
            }
            Token::Word(token) => {
                specs.push(token);
                state = ParseState::Module;
            }
        }
    }
    Ok(specs)
}

/// Splits pkg-config flags the way pkg-config does, with shell rules:
/// whitespace separates arguments, single quotes keep everything literal,
/// double quotes keep whitespace and honour `\` before `\`, `"`, `$` and a
/// backquote, and a `\` outside quotes escapes the next character.
pub fn shell_words(flags: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = flags.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => return Err(format!("unterminated ' in {flags:?}")),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('\\' | '"' | '$' | '`')) => word.push(c),
                            Some(c) => {
                                word.push('\\');
                                word.push(c);
                            }
                            None => return Err(format!("unterminated \" in {flags:?}")),
                        },
                        Some(c) => word.push(c),
                        None => return Err(format!("unterminated \" in {flags:?}")),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(c) = chars.next() {
                    word.push(c);
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    Ok(words)
}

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
    fn lookup_name(&self, kind: &str) -> String {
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

/// The native libraries of a pkg-config `Libs.private` line as CMake link
/// items: `-lfoo` becomes `foo`, `-framework Foo` stays one item, anything
/// else is passed through.
pub fn link_libraries(libs: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut tokens = libs.split_whitespace();
    while let Some(token) = tokens.next() {
        if token == "-framework" {
            if let Some(framework) = tokens.next() {
                items.push(format!("-framework {framework}"));
            }
        } else if let Some(name) = token.strip_prefix("-l").filter(|n| !n.starts_with(':')) {
            items.push(name.to_string());
        } else {
            items.push(token.to_string());
        }
    }
    items
}

/// `path` with `.` dropped and `..` applied to the component before it, as
/// the file system resolves them when no component is a symlink; a leading
/// `..` of a relative path is kept.
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(normal.components().next_back(), Some(Component::Normal(_))) {
                    normal.pop();
                } else if !normal.has_root() {
                    normal.push("..");
                }
            }
            other => normal.push(other),
        }
    }
    normal
}

fn forward_slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Keep generated header comments on one CMake source line.
fn comment_text(value: &str) -> String {
    value.replace(['\r', '\n'], " ")
}

/// Escape a value for a CMake quoted argument.
fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$")
        // A literal `;` would split the value into list items.
        .replace(';', "\\;")
}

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

#[cfg(test)]
mod test {
    use super::*;

    fn config(libdir: &str) -> CMakeConfig {
        CMakeConfig {
            name: "foo".into(),
            namespace: "Foo".into(),
            target: "foo".into(),
            version: "1.2.3".into(),
            prefix: "/usr".into(),
            libdir: libdir.into(),
            library_dir: libdir.into(),
            bindir: "/usr/bin".into(),
            stdlib: None,
            includedir: Some("/usr/include/foo-1".into()),
            includedir_root: "/usr/include".into(),
            compile_flags: None,
            requires: vec![],
            requires_private: vec![],
            shared: None,
            static_lib: None,
            pointer_width: Some(64),
        }
    }

    fn unix_shared() -> SharedLibrary {
        SharedLibrary::Unix {
            file: "libfoo.so.1.2.3".into(),
            soname: Some("libfoo.so.1".into()),
        }
    }

    fn static_lib() -> StaticLibrary {
        StaticLibrary {
            file: "libfoo.a".into(),
            link_libraries: link_libraries("-lpthread -lm -framework Security"),
        }
    }

    #[test]
    fn shared_and_static_targets() {
        let mut c = config("/usr/lib/x86_64-linux-gnu");
        c.compile_flags = Some("-DFOO_API=1 -DFOO_NO_THREADS=1".into());
        c.shared = Some(unix_shared());
        c.static_lib = Some(static_lib());
        let expected = concat!(
            "# Generated by cargo-c: CMake package configuration of foo 1.2.3.\n",
            "\n",
            "get_filename_component(_cargo_c_import_prefix \"${CMAKE_CURRENT_LIST_DIR}/../../../..\" ABSOLUTE)\n",
            "\n",
            "if(NOT TARGET Foo::foo)\n",
            "  add_library(Foo::foo SHARED IMPORTED)\n",
            "  set_target_properties(Foo::foo PROPERTIES\n",
            "    INTERFACE_INCLUDE_DIRECTORIES \"${_cargo_c_import_prefix}/include/foo-1\"\n",
            "    INTERFACE_COMPILE_OPTIONS \"SHELL:-DFOO_API=1 -DFOO_NO_THREADS=1\"\n",
            "    IMPORTED_LOCATION \"${_cargo_c_import_prefix}/lib/x86_64-linux-gnu/libfoo.so.1.2.3\"\n",
            "    IMPORTED_SONAME \"libfoo.so.1\"\n",
            "  )\n",
            "endif()\n",
            "\n",
            "if(NOT TARGET Foo::foo-static)\n",
            "  add_library(Foo::foo-static STATIC IMPORTED)\n",
            "  set_target_properties(Foo::foo-static PROPERTIES\n",
            "    INTERFACE_INCLUDE_DIRECTORIES \"${_cargo_c_import_prefix}/include/foo-1\"\n",
            "    INTERFACE_COMPILE_OPTIONS \"SHELL:-DFOO_API=1 -DFOO_NO_THREADS=1\"\n",
            "    IMPORTED_LOCATION \"${_cargo_c_import_prefix}/lib/x86_64-linux-gnu/libfoo.a\"\n",
            "    IMPORTED_LINK_INTERFACE_LANGUAGES \"C\"\n",
            "    INTERFACE_LINK_LIBRARIES \"pthread;m;-framework Security\"\n",
            "  )\n",
            "endif()\n",
            "\n",
            "unset(_cargo_c_import_prefix)\n",
        );
        assert_eq!(c.render_config(), expected);
        assert_eq!(
            c.install_dir(),
            PathBuf::from("/usr/lib/x86_64-linux-gnu/cmake/foo")
        );
    }

    #[test]
    fn static_only_takes_the_main_target_name() {
        let mut c = config("/usr/lib");
        c.static_lib = Some(static_lib());
        let rendered = c.render_config();
        assert!(rendered.contains("add_library(Foo::foo STATIC IMPORTED)"));
        assert!(!rendered.contains("Foo::foo-static"));
        assert!(!rendered.contains("SHARED"));
        assert!(rendered.contains("\"${CMAKE_CURRENT_LIST_DIR}/../../..\""));
    }

    #[test]
    fn windows_dll_with_import_library() {
        let mut c = config("/usr/lib");
        c.shared = Some(SharedLibrary::Windows {
            dll: "foo.dll".into(),
            import_library: "foo.dll.lib".into(),
        });
        let rendered = c.render_config();
        assert!(rendered.contains("IMPORTED_LOCATION \"${_cargo_c_import_prefix}/bin/foo.dll\""));
        assert!(rendered.contains("IMPORTED_IMPLIB \"${_cargo_c_import_prefix}/lib/foo.dll.lib\""));
        assert!(!rendered.contains("IMPORTED_SONAME"));
    }

    #[test]
    fn no_soname_and_no_header() {
        let mut c = config("/usr/lib");
        c.includedir = None;
        c.shared = Some(SharedLibrary::Unix {
            file: "libfoo.so".into(),
            soname: None,
        });
        let rendered = c.render_config();
        assert!(rendered.contains("IMPORTED_NO_SONAME TRUE"));
        assert!(!rendered.contains("INTERFACE_INCLUDE_DIRECTORIES"));
        assert!(!rendered.contains("INTERFACE_COMPILE_OPTIONS"));
    }

    #[test]
    fn libdir_outside_the_prefix_is_absolute() {
        let mut c = config("/opt/libs");
        c.shared = Some(unix_shared());
        let rendered = c.render_config();
        assert!(rendered.contains("set(_cargo_c_import_prefix \"/usr\")"));
        assert!(rendered.contains("IMPORTED_LOCATION \"/opt/libs/libfoo.so.1.2.3\""));
        assert!(rendered
            .contains("INTERFACE_INCLUDE_DIRECTORIES \"${_cargo_c_import_prefix}/include/foo-1\""));
    }

    #[test]
    fn values_are_escaped() {
        let mut c = config("/usr/lib");
        c.compile_flags = Some("-DFOO_NAME=\"a$b\" -DLIST=a;b".into());
        c.shared = Some(unix_shared());
        assert!(c
            .render_config()
            .contains("INTERFACE_COMPILE_OPTIONS \"SHELL:-DFOO_NAME=\\\"a\\$b\\\" -DLIST=a\\;b\""));
    }

    #[test]
    fn generator_expressions_are_rejected_as_literal_values() {
        let mut c = config("/usr/lib");
        c.compile_flags = Some("-DFOO=$<1:2>".into());
        let error = c.validate().unwrap_err();
        assert!(error.contains("pkg_config.cflags"), "{error}");
        assert!(error.contains("generator expressions"), "{error}");

        let mut c = config("/usr/lib");
        c.prefix = "/tmp/$<1:2>".into();
        let error = c.validate().unwrap_err();
        assert!(error.contains("prefix"), "{error}");
    }

    #[test]
    fn header_comments_are_sanitized() {
        let mut c = config("/usr/lib");
        c.version = "1.2.3\nset(INJECTED TRUE)".into();
        let rendered = c.render_config();
        assert_eq!(
            rendered.lines().next(),
            Some("# Generated by cargo-c: CMake package configuration of foo 1.2.3 set(INJECTED TRUE).")
        );
        assert!(!rendered.contains("\nset(INJECTED TRUE)"));

        let mut c = config("/usr/lib");
        c.name = "foo\nset(INJECTED TRUE)".into();
        let rendered = c.render_version();
        assert_eq!(
            rendered.lines().next(),
            Some("# Generated by cargo-c: CMake package version of foo set(INJECTED TRUE).")
        );
        assert!(!rendered.contains("\nset(INJECTED TRUE)"));
    }

    #[test]
    fn repeated_options_keep_their_arguments() {
        // Separate list items would let CMake de-duplicate the second
        // `-include`; one SHELL: group keeps both pairs.
        let mut c = config("/usr/lib");
        c.compile_flags = Some(" -include a.h -include b.h ".into());
        c.shared = Some(unix_shared());
        assert!(c
            .render_config()
            .contains("INTERFACE_COMPILE_OPTIONS \"SHELL:-include a.h -include b.h\"\n"));
        c.compile_flags = Some("  ".into());
        assert!(!c.render_config().contains("INTERFACE_COMPILE_OPTIONS"));
    }

    #[test]
    fn declared_pkg_config_dependencies_reach_the_targets() {
        let mut c = config("/usr/lib");
        c.name = "foo-1".into();
        c.requires = module_specs("glib-2.0 >= 2.56, zlib").unwrap();
        c.requires_private = module_specs("libffi").unwrap();
        c.shared = Some(unix_shared());
        c.static_lib = Some(static_lib());
        let rendered = c.render_config();
        // find_dependency can return() from this file. Initialize the prefix
        // only after those early-return paths so a failed lookup cannot leak it.
        let dependency = rendered.find("find_dependency(PkgConfig)").unwrap();
        let prefix = rendered
            .find("get_filename_component(_cargo_c_import_prefix")
            .unwrap();
        assert!(dependency < prefix);
        // The enclosing find_package's REQUIRED and QUIET decide how a
        // missing module is reported; an optional lookup ends not found.
        assert!(rendered.contains(
            "include(CMakeFindDependencyMacro)\nfind_dependency(PkgConfig)\n\
             if(NOT COMMAND _cargo_c_group_compile_options)\n"
        ));
        assert!(rendered.contains(
            "endif()\nset(_cargo_c_find_args)\n\
             if(${CMAKE_FIND_PACKAGE_NAME}_FIND_REQUIRED)\n  list(APPEND _cargo_c_find_args REQUIRED)\nendif()\n\
             if(${CMAKE_FIND_PACKAGE_NAME}_FIND_QUIETLY)\n  list(APPEND _cargo_c_find_args QUIET)\nendif()\n"
        ));
        assert!(rendered.contains(
            "_cargo_c_group_compile_options(PkgConfig::_cargo_c_foo_2d1_requires _cargo_c_foo_2d1_requires_CFLAGS_OTHER)\n"
        ));
        // Shared consumers: the public modules as pkg-config reports them.
        assert!(rendered.contains(
            "pkg_check_modules(_cargo_c_foo_2d1_requires ${_cargo_c_find_args} IMPORTED_TARGET \"glib-2.0>=2.56\" \"zlib\")\n\
             if(NOT _cargo_c_foo_2d1_requires_FOUND)\n\
             \x20 set(${CMAKE_FIND_PACKAGE_NAME}_FOUND FALSE)\n"
        ));
        assert!(rendered.contains("  return()\nendif()\n"));
        // Every module, private ones included, supplies the static metadata.
        assert!(rendered.contains(
            "pkg_check_modules(_cargo_c_foo_2d1_all ${_cargo_c_find_args} \"glib-2.0>=2.56\" \"zlib\" \"libffi\")\n"
        ));
        // Shared compile requirements use a private-only lookup, since the
        // public imported target already carries the public options.
        assert!(rendered.contains(
            "pkg_check_modules(_cargo_c_foo_2d1_private ${_cargo_c_find_args} \"libffi\")\n"
        ));
        // `-framework X` from the static metadata stays one link item.
        assert!(rendered.contains(
            "foreach(_cargo_c_item IN LISTS _cargo_c_foo_2d1_all_STATIC_LDFLAGS)\n\
             \x20 if(_cargo_c_framework)\n\
             \x20   list(APPEND _cargo_c_link \"-framework ${_cargo_c_item}\")\n"
        ));
        // A -l library found in the metadata's own -L directories is linked
        // by full path, so CMake knows its location for the run path.
        assert!(rendered.contains(
            "foreach(_cargo_c_item IN LISTS _cargo_c_foo_2d1_all_STATIC_LDFLAGS)\n\
             \x20 if(_cargo_c_item MATCHES \"^-L(.+)$\")\n\
             \x20   list(APPEND _cargo_c_dirs \"${CMAKE_MATCH_1}\")\n"
        ));
        assert!(rendered.contains(
            "  elseif(_cargo_c_item MATCHES \"^-L(.+)$\")\n\
             \x20   if(NOT MSVC)\n\
             \x20     list(APPEND _cargo_c_link \"${_cargo_c_item}\")\n\
             \x20   endif()\n\
             \x20 elseif(_cargo_c_item MATCHES \"^-l:(.+)$\")\n\
             \x20   set(_cargo_c_name \"${CMAKE_MATCH_1}\")\n\
             \x20   if(MSVC)\n\
             \x20     list(APPEND _cargo_c_link \"${_cargo_c_name}\")\n"
        ));
        assert!(rendered.contains(
            "  elseif(_cargo_c_item MATCHES \"^-l([^:].*)$\")\n\
             \x20   set(_cargo_c_name \"${CMAKE_MATCH_1}\")\n\
             \x20   unset(_cargo_c_foo_2d1_lib_${_cargo_c_name} CACHE)\n\
             \x20   if(_cargo_c_dirs)\n\
             \x20     find_library(_cargo_c_foo_2d1_lib_${_cargo_c_name} NAMES \"${_cargo_c_name}\" PATHS ${_cargo_c_dirs} NO_DEFAULT_PATH)\n\
             \x20     mark_as_advanced(_cargo_c_foo_2d1_lib_${_cargo_c_name})\n\
             \x20   endif()\n\
             \x20   if(_cargo_c_foo_2d1_lib_${_cargo_c_name})\n\
             \x20     list(APPEND _cargo_c_link \"${_cargo_c_foo_2d1_lib_${_cargo_c_name}}\")\n\
             \x20   else()\n\
             \x20     list(APPEND _cargo_c_link \"${_cargo_c_name}\")\n\
             \x20   endif()\n"
        ));
        assert!(rendered.contains(
            "  add_library(_cargo_c_foo_2d1_static_requires INTERFACE IMPORTED)\n\
             \x20 set_target_properties(_cargo_c_foo_2d1_static_requires PROPERTIES\n\
             \x20   INTERFACE_INCLUDE_DIRECTORIES \"${_cargo_c_foo_2d1_all_STATIC_INCLUDE_DIRS}\"\n\
             \x20   INTERFACE_LINK_LIBRARIES \"${_cargo_c_link}\"\n\
             \x20 )\nendif()\n\
             _cargo_c_group_compile_options(_cargo_c_foo_2d1_static_requires _cargo_c_foo_2d1_all_STATIC_CFLAGS_OTHER)\n"
        ));
        // The private modules' headers, which a public header may include,
        // reach shared consumers without their libraries.
        assert!(rendered.contains(
            "  add_library(_cargo_c_foo_2d1_private_compile INTERFACE IMPORTED)\n\
             \x20 set_target_properties(_cargo_c_foo_2d1_private_compile PROPERTIES\n\
             \x20   INTERFACE_INCLUDE_DIRECTORIES \"${_cargo_c_foo_2d1_private_INCLUDE_DIRS}\"\n\
             \x20 )\nendif()\n\
             _cargo_c_group_compile_options(_cargo_c_foo_2d1_private_compile _cargo_c_foo_2d1_private_CFLAGS_OTHER)\n"
        ));
        assert!(rendered.contains(
            "IMPORTED_SONAME \"libfoo.so.1\"\n    INTERFACE_LINK_LIBRARIES \"PkgConfig::_cargo_c_foo_2d1_requires;_cargo_c_foo_2d1_private_compile\"\n"
        ));
        assert!(rendered.contains(
            "INTERFACE_LINK_LIBRARIES \"pthread;m;-framework Security;_cargo_c_foo_2d1_static_requires\""
        ));
        // Only the lookups a built library needs are made.
        let mut shared_public = c.clone();
        shared_public.static_lib = None;
        shared_public.requires_private.clear();
        assert!(!shared_public.render_config().contains("_all"));
        // Without declared dependencies FindPkgConfig is not needed.
        assert!(!config("/usr/lib").render_config().contains("PkgConfig"));
    }

    #[test]
    fn requirement_lists_split_like_pkg_config() {
        // Commas and whitespace separate modules; an operator and its
        // version belong to the module before them.
        assert_eq!(
            module_specs("dep leaf, glib-2.0 >= 2.56,zlib  libffi<4 c != 1").unwrap(),
            ["dep", "leaf", "glib-2.0>=2.56", "zlib", "libffi<4", "c!=1"]
        );
        assert_eq!(module_specs(" , ").unwrap(), Vec::<String>::new());
        // An operator binds whatever whitespace surrounds it.
        for spaced in ["dep >=1.0", "dep>= 1.0", "dep>=1.0", "dep  >=  1.0"] {
            assert_eq!(module_specs(spaced).unwrap(), ["dep>=1.0"], "{spaced}");
        }
        assert_eq!(module_specs("dep = 1.0").unwrap(), ["dep=1.0"]);
        assert_eq!(module_specs("dep <= 1.0").unwrap(), ["dep<=1.0"]);
        assert_eq!(module_specs("a !=2,b<3 c").unwrap(), ["a!=2", "b<3", "c"]);
    }

    #[test]
    fn malformed_requirement_lists_are_rejected() {
        for requires in [
            ">= 1.0 foo",
            "foo >=",
            "foo >= < 1.0",
            "foo>=1.0 >=2.0",
            "foo != 1.0 != 2.0",
            "foo >> 1.0",
            "foo >=< 1.0",
            "foo == 1.0",
        ] {
            assert!(module_specs(requires).is_err(), "{requires:?} was accepted");
        }
    }

    #[test]
    fn an_excluded_version_is_checked_outside_pkg_check_modules() {
        // FindPkgConfig has no `!=`: the module is looked up without the
        // constraint and the excluded version refused afterwards.
        let mut c = config("/usr/lib");
        c.requires = module_specs("dep != 1.0, zlib").unwrap();
        c.shared = Some(unix_shared());
        let rendered = c.render_config();
        assert!(rendered.contains(
            "pkg_check_modules(_cargo_c_foo_requires ${_cargo_c_find_args} IMPORTED_TARGET \"dep\" \"zlib\")\n"
        ));
        // `!= 1.0` is `< 1.0` or `> 1.0`, both compared by pkg-config itself
        // (CMake's VERSION_EQUAL would take 1.0beta for 1.0).
        assert!(rendered.contains(
            "pkg_check_modules(_cargo_c_foo_requires_excluded0_below QUIET \"dep<1.0\")\n\
             pkg_check_modules(_cargo_c_foo_requires_excluded0_above QUIET \"dep>1.0\")\n\
             if(NOT _cargo_c_foo_requires_excluded0_below_FOUND AND NOT _cargo_c_foo_requires_excluded0_above_FOUND)\n\
             \x20 set(${CMAKE_FIND_PACKAGE_NAME}_FOUND FALSE)\n\
             \x20 set(${CMAKE_FIND_PACKAGE_NAME}_NOT_FOUND_MESSAGE \"dep 1.0 is excluded by dep != 1.0\")\n"
        ));
        assert!(!rendered.contains("VERSION_EQUAL \"1.0\""));
        // No module specification handed to FindPkgConfig carries `!=`.
        assert!(!rendered.contains("\"dep!=1.0\""));
    }

    #[test]
    fn parent_components_do_not_shift_the_prefix() {
        // lib/../lib64 is lib64: three levels from the configuration file.
        let mut c = config("/usr/lib/../lib64");
        c.static_lib = Some(static_lib());
        let rendered = c.render_config();
        assert!(rendered.contains("\"${CMAKE_CURRENT_LIST_DIR}/../../..\" ABSOLUTE"));
        assert!(rendered.contains("IMPORTED_LOCATION \"${_cargo_c_import_prefix}/lib64/libfoo.a\""));
        let mut outside = config("/opt/x/../libs");
        outside.static_lib = Some(static_lib());
        assert!(outside
            .render_config()
            .contains("IMPORTED_LOCATION \"/opt/libs/libfoo.a\""));
    }

    #[test]
    fn pkg_config_variables_in_flags_become_installation_paths() {
        // The generated .pc defines prefix, exec_prefix, libdir and
        // includedir; the same references resolve to the installed paths.
        let mut c = config("/usr/lib");
        c.compile_flags = Some(
            "-I${includedir}/extra -DROOT=${prefix} -DEXEC=${exec_prefix} -L${libdir} -DOTHER=${other}"
                .into(),
        );
        c.shared = Some(unix_shared());
        assert!(c.render_config().contains(
            "INTERFACE_COMPILE_OPTIONS \"SHELL:-I${_cargo_c_import_prefix}/include/extra \
             -DROOT=${_cargo_c_import_prefix} -DEXEC=${_cargo_c_import_prefix} \
             -L${_cargo_c_import_prefix}/lib -DOTHER=\\${other}\""
        ));
    }

    #[test]
    fn version_compatibility() {
        let version = config("/usr/lib").render_version();
        assert!(version.contains("set(PACKAGE_VERSION \"1.2.3\")"));
        // Quoted dereferences: an undefined variable (no version requested,
        // no enabled language) must compare as empty, not as its own name.
        assert!(version.contains("if(NOT \"${PACKAGE_FIND_VERSION_RANGE}\" STREQUAL \"\")"));
        assert!(version.contains("elseif(\"${PACKAGE_FIND_VERSION}\" STREQUAL \"\")"));
        assert!(version
            .contains("if(\"${PACKAGE_FIND_VERSION}\" VERSION_EQUAL \"${PACKAGE_VERSION}\")"));
        assert!(version.contains("elseif(\"${PACKAGE_FIND_VERSION_MAJOR}\" STREQUAL \"1\")"));
        assert!(version.contains(
            "if(NOT \"${CMAKE_SIZEOF_VOID_P}\" STREQUAL \"\" AND NOT \"${CMAKE_SIZEOF_VOID_P}\" STREQUAL \"8\")"
        ));

        let mut c = config("/usr/lib");
        c.version = "0.4.1".into();
        c.pointer_width = None;
        let version = c.render_version();
        assert!(version.contains(
            "elseif(\"${PACKAGE_FIND_VERSION_MAJOR}\" STREQUAL \"0\" AND \"${PACKAGE_FIND_VERSION_MINOR}\" STREQUAL \"4\")"
        ));
        assert!(!version.contains("CMAKE_SIZEOF_VOID_P"));
    }

    #[test]
    fn link_items() {
        assert_eq!(
            link_libraries(
                "-lkernel32 ws2_32.lib -l:libstd-1.so -framework CoreFoundation -Wl,-z,now"
            ),
            vec![
                "kernel32",
                "ws2_32.lib",
                "-l:libstd-1.so",
                "-framework CoreFoundation",
                "-Wl,-z,now"
            ]
        );
    }

    #[test]
    fn consumer_flags_are_split_as_pkg_config_splits_them() {
        // pkg-config splits Cflags with shell rules: quotes and backslashes
        // keep whitespace inside one argument and are not part of it.
        assert_eq!(
            shell_words(r#"-DA=1  -DNAME="hello world" -I'/opt/my dir' -DB=a\ b -DC="q\"x""#)
                .unwrap(),
            vec![
                "-DA=1",
                "-DNAME=hello world",
                "-I/opt/my dir",
                "-DB=a b",
                "-DC=q\"x"
            ]
        );
        assert_eq!(shell_words("").unwrap(), Vec::<String>::new());
        assert!(shell_words("-DA=\"open").is_err());
        assert!(shell_words("-DA='open").is_err());
    }

    #[test]
    fn dependency_lookup_names_do_not_collide() {
        let mut hyphen = config("/usr/lib");
        hyphen.name = "foo-bar".into();
        let mut underscore = config("/usr/lib");
        underscore.name = "foo_bar".into();
        assert_eq!(
            hyphen.lookup_name("requires"),
            "_cargo_c_foo_2dbar_requires"
        );
        assert_eq!(
            underscore.lookup_name("requires"),
            "_cargo_c_foo_5fbar_requires"
        );
        assert_ne!(
            hyphen.lookup_name("requires"),
            underscore.lookup_name("requires")
        );

        let mut unicode = config("/usr/lib");
        unicode.name = "fø".into();
        assert_eq!(unicode.lookup_name("all"), "_cargo_c_f_c3_b8_all");
    }

    #[test]
    fn config_file_names_are_lowercase() {
        // find_package(Foo) looks for foo-config.cmake (or FooConfig.cmake).
        assert_eq!(config_file_name("Foo"), "foo-config.cmake");
        assert_eq!(version_file_name("Foo"), "foo-config-version.cmake");
        assert_eq!(
            install_dir(Path::new("/usr/lib"), "Foo"),
            PathBuf::from("/usr/lib/cmake/Foo")
        );
    }

    #[test]
    fn a_deployed_dynamic_stdlib_is_linked_with_both_targets() {
        let mut c = config("/usr/lib/plugins");
        c.libdir = "/usr/lib".into();
        c.shared = Some(unix_shared());
        c.static_lib = Some(static_lib());
        c.stdlib = Some("libstd-abc.so".into());
        let rendered = c.render_config();
        // The stdlib sits in libdir, not in the install_subdir of the library.
        assert_eq!(
            rendered
                .matches("INTERFACE_LINK_LIBRARIES \"${_cargo_c_import_prefix}/lib/libstd-abc.so")
                .count(),
            1
        );
        assert!(rendered.contains(
            "INTERFACE_LINK_LIBRARIES \"pthread;m;-framework Security;${_cargo_c_import_prefix}/lib/libstd-abc.so\""
        ));
        assert!(rendered.contains(
            "IMPORTED_LOCATION \"${_cargo_c_import_prefix}/lib/plugins/libfoo.so.1.2.3\""
        ));
    }
}
