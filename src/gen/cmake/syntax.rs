use std::path::{Path, PathBuf};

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
pub(super) fn normalize(path: &Path) -> PathBuf {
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

pub(super) fn forward_slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Keep generated header comments on one CMake source line.
pub(super) fn comment_text(value: &str) -> String {
    value.replace(['\r', '\n'], " ")
}

/// Escape a value for a CMake quoted argument.
pub(super) fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$")
        // A literal `;` would split the value into list items.
        .replace(';', "\\;")
}
