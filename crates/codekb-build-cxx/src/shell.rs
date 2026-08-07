//! Conservative shell-word splitting for the `command` form of a Clang JSON
//! Compilation Database entry.
//!
//! This is intentionally not a full POSIX shell grammar: it supports the
//! subset real compilation databases actually rely on to keep a compiler
//! flag together — single quotes, double quotes with backslash escaping of
//! `"`, `\`, `$`, and `` ` ``, and bare backslash escaping outside quotes.
//! No external shell is invoked and no expansion (`$VAR`, globbing,
//! command substitution) is performed; characters with special shell
//! meaning outside of quoting/escaping are treated literally.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Normal,
    Single,
    Double,
}

/// Split `command` into argv-style words, honoring single quotes, double
/// quotes, and backslash escaping.
///
/// # Errors
///
/// Returns a human-readable reason if `command` ends with an unterminated
/// quote or a trailing, dangling backslash.
pub(crate) fn split_shell_words(command: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut state = State::Normal;
    let mut chars = command.chars().peekable();

    while let Some(c) = chars.next() {
        match state {
            State::Normal => match c {
                ' ' | '\t' | '\n' | '\r' => {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                '\'' => {
                    state = State::Single;
                    in_token = true;
                }
                '"' => {
                    state = State::Double;
                    in_token = true;
                }
                '\\' => match chars.next() {
                    Some(escaped) => {
                        current.push(escaped);
                        in_token = true;
                    }
                    None => return Err("command ends with a dangling backslash".to_owned()),
                },
                other => {
                    current.push(other);
                    in_token = true;
                }
            },
            State::Single => {
                if c == '\'' {
                    state = State::Normal;
                } else {
                    current.push(c);
                }
            }
            State::Double => match c {
                '"' => state = State::Normal,
                '\\' => match chars.peek() {
                    Some('"' | '\\' | '$' | '`') => {
                        if let Some(escaped) = chars.next() {
                            current.push(escaped);
                        }
                    }
                    _ => current.push('\\'),
                },
                other => current.push(other),
            },
        }
    }

    match state {
        State::Single => Err("command has an unterminated single quote".to_owned()),
        State::Double => Err("command has an unterminated double quote".to_owned()),
        State::Normal => {
            if in_token {
                tokens.push(current);
            }
            Ok(tokens)
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use super::split_shell_words;

    #[test]
    fn splits_on_plain_whitespace() {
        assert_eq!(
            split_shell_words("clang++ -std=c++17 -c src/a.cpp").unwrap(),
            vec!["clang++", "-std=c++17", "-c", "src/a.cpp"]
        );
    }

    #[test]
    fn collapses_repeated_whitespace() {
        assert_eq!(
            split_shell_words("a   b\t\tc").unwrap(),
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn single_quotes_preserve_spaces_literally() {
        assert_eq!(
            split_shell_words("clang++ -DMSG='a b' -c f.cpp").unwrap(),
            vec!["clang++", "-DMSG=a b", "-c", "f.cpp"]
        );
    }

    #[test]
    fn double_quotes_preserve_spaces_and_allow_escapes() {
        assert_eq!(
            split_shell_words(r#"clang++ -DMSG="a b" -DQ="say \"hi\"""#).unwrap(),
            vec!["clang++", "-DMSG=a b", r#"-DQ=say "hi""#]
        );
    }

    #[test]
    fn backslash_escapes_a_space_outside_quotes() {
        assert_eq!(
            split_shell_words(r"clang++ path\ with\ space.cpp").unwrap(),
            vec!["clang++", "path with space.cpp"]
        );
    }

    #[test]
    fn empty_quoted_argument_yields_empty_token() {
        assert_eq!(
            split_shell_words("clang++ '' -c f.cpp").unwrap(),
            vec!["clang++", "", "-c", "f.cpp"]
        );
    }

    #[test]
    fn empty_command_yields_no_tokens() {
        assert_eq!(split_shell_words("   ").unwrap(), Vec::<String>::new());
        assert_eq!(split_shell_words("").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn unterminated_single_quote_is_an_error() {
        assert!(split_shell_words("clang++ 'unterminated").is_err());
    }

    #[test]
    fn unterminated_double_quote_is_an_error() {
        assert!(split_shell_words("clang++ \"unterminated").is_err());
    }

    #[test]
    fn dangling_backslash_is_an_error() {
        assert!(split_shell_words("clang++ trailing\\").is_err());
    }

    #[test]
    fn adjacent_quotes_join_into_one_token() {
        assert_eq!(
            split_shell_words(r#"clang++ -D'A'"B""#).unwrap(),
            vec!["clang++", "-DAB"]
        );
    }
}
