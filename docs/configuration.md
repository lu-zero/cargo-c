# Configuration

Override cargo-c through `package.metadata.capi` in `Cargo.toml`.

```toml
[package.metadata.capi]
# Configures the minimum required cargo-c version. Trying to run with an
# older version causes an error.
min_version = "0.6.10"
```

## Header generation

See also [Header generation](headers.md) for cbindgen vs cheadergen.

```toml
[package.metadata.capi.header]
# Used as header file name. By default this is equal to the crate name.
# The name can be with or without the header filename extension `.h`
name = "new_name"
# Install the header into a subdirectory with the name of the crate. This
# is enabled by default, pass `false` or "" to disable it.
subdirectory = "libfoo-2.0/foo"
# Generate the header file with `cbindgen`, or copy a pre-generated header
# from the `assets` subdirectory. By default a header is generated.
generation = true
# Can be use to disable header generation completely.
# This can be used when generating dynamic modules instead of an actual library.
enabled = true
# Whether to emit library version constants (e.g. `FOO_MAJOR`, `FOO_MINOR` and
# `FOO_PATCH`) at the top of the header file. Enabled by default.
emit_version_constants = true
```

## `pkg-config` file generation

```toml
[package.metadata.capi.pkg_config]
# Used as the package name in the pkg-config file and defaults to the crate name.
name = "libfoo"
# Used as the pkg-config file name and defaults to the crate name.
filename = "libfoo-2.0"
# Used as the package description in the pkg-config file and defaults to the crate description.
description = "some description"
# Used as the package version in the pkg-config file and defaults to the crate version.
version = "1.2.3"
# Used as the Requires field in the pkg-config file, if defined
requires = "gstreamer-1.0, gstreamer-base-1.0"
# Used as the Requires.private field in the pkg-config file, if defined
requires_private = "gobject-2.0, glib-2.0 >= 2.56.0, gmodule-2.0"
# Appended to the Cflags field after the include search path, if defined.
# Useful for the preprocessor definitions a consumer of the headers needs.
cflags = "-DFOO_STATIC_API=1 -DFOO_NO_THREADS=1"
# Strip the include search path from the last n components, useful to support installing in a
# subdirectory but then include with the path. By default it is 0. If the logical path is
# exhausted, both pkg-config and CMake use the historical `/` fallback.
strip_include_path_components = 1
```

## CMake package generation

When the table is present for a non-plugin library, `<name>-config.cmake` and
`<name>-config-version.cmake` (the name lowercased, as `find_package` looks for
it) are generated and installed to `{libdir}/cmake/<name>`, so
`find_package(<name>)` finds the library. Without the table nothing is
generated. Plugin modules (`library.plugin = true`) are dlopened rather than
linked and do not get CMake package files; `install_subdir` alone does not
disable generation.

```toml
[package.metadata.capi.cmake]
# Package name for find_package(). Defaults to the pkg-config file name.
name = "libfoo"
# Namespace of the imported targets. Defaults to the package name.
namespace = "Foo"
# Imported target name. Defaults to the library name.
target = "foo"
```

The table must be a TOML table. `name` must be a non-empty single path
component; `namespace` and `target` must be non-empty `::`-separated segments.
These values may contain ASCII alphanumerics, `_`, `-`, `.` and `+`; path
separators, empty segments and `.`/`..` components are rejected so generated
files stay in the documented directory and target names remain valid.

`<namespace>::<target>` is the shared library when one is built, the static one
otherwise; when both are built, `<namespace>::<target>-static` is the static one,
carrying the native libraries it needs. The targets carry the include path and
`pkg_config.cflags` (one `SHELL:` group, split with the shell rules pkg-config
uses, with `${prefix}`, `${exec_prefix}`, `${libdir}` and `${includedir}`
resolved to the installed paths) as their interface, and a Rust standard library
deployed with `-C prefer-dynamic` as a link dependency. The `${...}` expansion
in `pkg_config.cflags` is textual and does not add quoting; quote a reference
when its installed path may contain whitespace. Literal CMake generator
expressions (`$<...>`) are rejected in configuration values and install paths
because CMake would otherwise evaluate them in consumer properties. Dependency
flags also remain subject to FindPkgConfig's own
escaping limits. The modules of
`pkg_config.requires` are found through CMake's `FindPkgConfig`: the shared
target links them and takes the compile requirements of `requires_private`,
with public and private compile requirements looked up separately so public
options are not repeated. The static target links every declared module with
its `--static` metadata (`requires_private` included). Requirement operators
are `=`, `!=`, `<`, `>`, `<=` and `>=`; use `=`, not `==`. A missing module
fails a `REQUIRED` lookup and makes an optional one report the package not
found. Paths are relative to the
installed configuration file when they lie under the prefix. This permits
relocation where the platform's linker metadata also permits it; Mach-O dylibs
retain absolute install names, so moving them also requires updating those
names. Generated configs use `SHELL:` compile-option groups and require CMake
3.15 or newer. On Windows, a shared target is generated only when an import
library is available. The version file accepts a request for the same major
version (the same minor version below 1.0) that is not newer than the installed
one, and refuses a consumer with a different pointer width. `EXACT` uses
CMake's numeric version comparison, so `0.1 EXACT` accepts `0.1.0`. CMake
version ranges are rejected explicitly rather than partially honored.

## Library generation

```toml
[package.metadata.capi.library]
# Used as the library name and defaults to the crate name. This might get
# prefixed with `lib` depending on the target platform.
name = "new_name"
# dlopen plugin *module*. See docs/plugins.md.
# Requires `install_subdir`. Incompatible with `versioning = true`.
plugin = false
# Used as library version and defaults to the crate version. How this is used
# depends on the target platform.
version = "1.2.3"
# Used to install the library to a subdirectory of `libdir`.
# Required when `plugin = true`.
install_subdir = "gstreamer-1.0"
# Used to disable versioning links when installing the dynamic library
versioning = false
# Instead of using semver, select a fixed number of version components for your SONAME version suffix:
# Setting this to 1 with a version of 0.0.0 allows a suffix of `.so.0`
# Setting this to 3 always includes the full version in the SONAME (indicate any update is ABI breaking)
#version_suffix_components = 2
# Add `-Cpanic=abort` to the RUSTFLAGS automatically, it may be useful in case
# something might panic in the crates used by the library.
rustflags = "-Cpanic=abort"
# Used to disable the generation of additional import library file in platforms
# that have the concept such as Windows
import_library = false

[package.metadata.capi.library.target.'cfg(target_os = "linux")']
# Add target-specific rustflags, the are folded with the main rustflags above
# Note that multiple --version-script support is heavily linker dependent.
rustflags = "-Clink-arg=-Wl,--version-script=assets/version.map"
```

## Custom data install

```toml
[package.metadata.capi.install.data]
# Used to install the data to a subdirectory of `datadir`. By default it is the same as `name`
subdirectory = "foodata"
# Copy the pre-generated data files found in {root_dir}/{from} to {datadir}/{to}/{matched subdirs}
# If {from} is a single path instead of a glob, the destination is {datapath}/{to}.
# datapath is {datadir}/{subdirectory}
asset = [{from="pattern/with/or/without/**/*", to="destination"}]
# Copy the pre-generated data files found in {OUT_DIR}/{from} to {includedir}/{to}/{matched subdirs}
# If {from} is a single path instead of a glob, the destination is {datapath}/{to}.
# datapath is {datadir}/{subdirectory}
generated = [{from="pattern/with/or/without/**/*", to="destination"}]

[package.metadata.capi.install.include]
# Copy the pre-generated includes found in {root_dir}/{from} to {includedir}/{to}/{matched subdirs}
# If {from} is a single path instead of a glob, the destination is {includepath}/{to}.
# includepath is {includedir}/{header.subdirectory}
asset = [{from="pattern/with/or/without/**/*", to="destination"}]
# Copy the pre-generated includes found in {OUT_DIR}/{from} to {includedir}/{to}/{matched subdirs}
# If {from} is a single path instead of a glob, the destination is {includedpath}/{to}.
# includepath is {includedir}/{header.subdirectory}
generated = [{from="pattern/with/or/without/**/*", to="destination"}]
```

## Notes

Do **not** pass `RUSTFLAGS` that are managed by cargo through other means, (e.g. the flags driven by `[profiles]` or the flags driven by `[target.<>]`), cargo-c effectively builds as if the *target* is always explicitly passed.
