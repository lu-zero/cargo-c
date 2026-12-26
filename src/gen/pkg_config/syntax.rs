use std::path::{Component, Path, PathBuf};

pub(super) fn canonicalize<P: AsRef<Path>>(path: P) -> String {
    let path = path.as_ref();
    if path.as_os_str().is_empty() {
        return String::from("/");
    }

    let mut normal = PathBuf::new();
    let mut first = true;
    for component in path.components() {
        match component {
            Component::CurDir => {
                if first && !path.has_root() {
                    normal.push(".");
                }
            }
            Component::ParentDir => {
                // CurDir is a no-op, including when it precedes a parent.
                while matches!(normal.components().next_back(), Some(Component::CurDir)) {
                    normal.pop();
                }

                // A pkg-config variable is expanded after this lexical
                // normalization, so its depth is unknown and must not be
                // popped. Real path components retain the usual meaning.
                let poppable = match normal.components().next_back() {
                    Some(Component::Normal(name)) => {
                        let name = name.to_string_lossy();
                        !(name.starts_with("${") && name.ends_with('}'))
                    }
                    _ => false,
                };
                if poppable {
                    normal.pop();
                } else {
                    let at_root = normal.has_root()
                        && normal.components().all(|component| {
                            matches!(component, Component::Prefix(_) | Component::RootDir)
                        });
                    if !at_root {
                        normal.push("..");
                    }
                }
            }
            _ => normal.push(component),
        }
        first = false;
    }

    if normal.as_os_str().is_empty() {
        if path.has_root() {
            String::from("/")
        } else {
            String::from(".")
        }
    } else {
        let rendered = normal.to_string_lossy();
        if cfg!(windows) {
            rendered.replace('\\', "/")
        } else {
            rendered.into_owned()
        }
    }
}

/// Strip include-path components for both pkg-config and CMake. The
/// historical pkg-config fallback is an empty path, which `canonicalize`
/// renders as `/`; return that path directly for the CMake consumer too.
pub(crate) fn strip_include_path(path: &Path, components: usize) -> PathBuf {
    match path.ancestors().nth(components) {
        Some(path) if !path.as_os_str().is_empty() => path.to_path_buf(),
        _ => PathBuf::from("/"),
    }
}
