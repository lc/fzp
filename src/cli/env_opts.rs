//! Environment variable option loading (`FZP_DEFAULT_OPTS`, `FZF_DEFAULT_OPTS`,
//! `FZP_DEFAULT_COMMAND`, `FZF_DEFAULT_COMMAND`) and POSIX shell word splitting.

use std::env;

/// Splits a shell-style option string into individual argument words.
///
/// Honors POSIX single quotes, double quotes, and backslash escaping. Unlike a full
/// shell parser, `#` is treated as a literal character so flag values such as color
/// hex codes or prompts pass through intact.
pub fn split_shell_words(input: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' | '\n' | '\r' => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '\'' {
                        closed = true;
                        break;
                    }
                    cur.push(c);
                }
                if !closed {
                    return Err("unterminated single quote in default options".to_string());
                }
            }
            '"' => {
                in_word = true;
                let mut closed = false;
                while let Some(c) = chars.next() {
                    if c == '"' {
                        closed = true;
                        break;
                    }
                    if c == '\\' {
                        match chars.peek().copied() {
                            Some(esc @ ('"' | '\\' | '$' | '`')) => {
                                chars.next();
                                cur.push(esc);
                            }
                            Some('\n') => {
                                chars.next();
                            }
                            Some(_) => {
                                cur.push('\\');
                            }
                            None => {
                                return Err(
                                    "unterminated double quote in default options".to_string()
                                );
                            }
                        }
                    } else {
                        cur.push(c);
                    }
                }
                if !closed {
                    return Err("unterminated double quote in default options".to_string());
                }
            }
            '\\' => match chars.next() {
                Some('\n') => {}
                Some(escaped) => {
                    in_word = true;
                    cur.push(escaped);
                }
                None => {
                    return Err("trailing backslash in default options".to_string());
                }
            },
            other => {
                in_word = true;
                cur.push(other);
            }
        }
    }

    if in_word {
        words.push(cur);
    }

    Ok(words)
}

fn resolve_env_fallback(
    primary_name: &str,
    primary: Result<String, env::VarError>,
    fallback_name: &str,
    fallback: Result<String, env::VarError>,
) -> Result<Option<String>, String> {
    match primary {
        Ok(val) => Ok(Some(val)),
        Err(env::VarError::NotUnicode(_)) => {
            Err(format!("{primary_name} contains invalid UTF-8"))
        }
        Err(env::VarError::NotPresent) => match fallback {
            Ok(val) => Ok(Some(val)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(env::VarError::NotUnicode(_)) => {
                Err(format!("{fallback_name} contains invalid UTF-8"))
            }
        },
    }
}

/// Reads default CLI options from `FZP_DEFAULT_OPTS` if set, otherwise `FZF_DEFAULT_OPTS`.
pub fn read_default_opts() -> Result<Vec<String>, String> {
    let raw = resolve_env_fallback(
        "FZP_DEFAULT_OPTS",
        env::var("FZP_DEFAULT_OPTS"),
        "FZF_DEFAULT_OPTS",
        env::var("FZF_DEFAULT_OPTS"),
    )?;
    match raw {
        Some(s) => split_shell_words(&s),
        None => Ok(Vec::new()),
    }
}

/// Reads the default input command from `FZP_DEFAULT_COMMAND` if set, otherwise
/// `FZF_DEFAULT_COMMAND`. Empty or whitespace-only values disable the override.
pub fn read_default_command() -> Result<Option<String>, String> {
    let raw = resolve_env_fallback(
        "FZP_DEFAULT_COMMAND",
        env::var("FZP_DEFAULT_COMMAND"),
        "FZF_DEFAULT_COMMAND",
        env::var("FZF_DEFAULT_COMMAND"),
    )?;
    Ok(raw.filter(|s| !s.trim().is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn split_shell_words_handles_quotes_escapes_and_empty_tokens() {
        assert_eq!(
            split_shell_words("--height=40% --layout reverse").unwrap(),
            vec!["--height=40%", "--layout", "reverse"]
        );
        assert_eq!(
            split_shell_words("--preview 'bat --color=always {}' --prompt \"fzp> \"").unwrap(),
            vec!["--preview", "bat --color=always {}", "--prompt", "fzp> "]
        );
        assert_eq!(
            split_shell_words("--bind='ctrl-y:execute(echo \"hi\")' --header ''").unwrap(),
            vec!["--bind=ctrl-y:execute(echo \"hi\")", "--header", ""]
        );
        assert_eq!(
            split_shell_words(r#"--prompt=a\ b --header="line \"1\" \\ \x""#).unwrap(),
            vec!["--prompt=a b", r#"--header=line "1" \ \x"#]
        );
        assert_eq!(
            split_shell_words("  \t\n  ").unwrap(),
            Vec::<String>::new()
        );
        assert!(split_shell_words("--preview 'unclosed").is_err());
        assert!(split_shell_words("--preview \"unclosed").is_err());
        assert!(split_shell_words("--preview trailing\\").is_err());
    }

    #[test]
    fn env_fallback_precedence_and_invalid_utf8() {
        assert_eq!(
            resolve_env_fallback(
                "FZP_DEFAULT_OPTS",
                Ok("--ansi".to_string()),
                "FZF_DEFAULT_OPTS",
                Ok("--tac".to_string()),
            )
            .unwrap(),
            Some("--ansi".to_string())
        );
        // Explicit empty primary env var opts out of the fallback instead of inheriting it.
        assert_eq!(
            resolve_env_fallback(
                "FZP_DEFAULT_OPTS",
                Ok(String::new()),
                "FZF_DEFAULT_OPTS",
                Ok("--tac".to_string()),
            )
            .unwrap(),
            Some(String::new())
        );
        assert_eq!(
            resolve_env_fallback(
                "FZP_DEFAULT_OPTS",
                Err(env::VarError::NotPresent),
                "FZF_DEFAULT_OPTS",
                Ok("--tac".to_string()),
            )
            .unwrap(),
            Some("--tac".to_string())
        );
        assert_eq!(
            resolve_env_fallback(
                "FZP_DEFAULT_OPTS",
                Err(env::VarError::NotPresent),
                "FZF_DEFAULT_OPTS",
                Err(env::VarError::NotPresent),
            )
            .unwrap(),
            None
        );
        assert!(resolve_env_fallback(
            "FZP_DEFAULT_COMMAND",
            Err(env::VarError::NotUnicode(OsString::from("bad"))),
            "FZF_DEFAULT_COMMAND",
            Ok("rg --files".to_string()),
        )
        .is_err());
        assert!(resolve_env_fallback(
            "FZP_DEFAULT_COMMAND",
            Err(env::VarError::NotPresent),
            "FZF_DEFAULT_COMMAND",
            Err(env::VarError::NotUnicode(OsString::from("bad"))),
        )
        .is_err());
    }
}
