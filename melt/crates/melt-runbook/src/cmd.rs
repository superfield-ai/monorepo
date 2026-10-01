//! Turning a `MELT_CMD` string into a program and arguments, with no shell (blueprint WORKER-X-006).
//!
//! Words split on whitespace. Double quotes group words, and a backslash inside quotes escapes a quote or a backslash.
//! Nothing else is special. `;`, `|`, `&&`, `$(...)`, and `*` are ordinary text, and an unterminated quote is an error, so a
//! command can never be re-read differently by something downstream.

#[derive(Debug, PartialEq, Eq)]
pub struct SplitError(pub &'static str);

pub fn split_command(s: &str) -> Result<Vec<String>, SplitError> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\0' => return Err(SplitError("NUL byte in command")),
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        None => return Err(SplitError("unterminated quote")),
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(e @ ('"' | '\\')) => cur.push(e),
                            _ => return Err(SplitError(
                                "a backslash inside quotes may only escape a quote or a backslash",
                            )),
                        },
                        Some(ch) => cur.push(ch),
                    }
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    if words.is_empty() {
        return Err(SplitError("empty command"));
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        split_command(s).unwrap()
    }

    #[test]
    fn splits_on_whitespace_and_groups_quotes() {
        assert_eq!(
            words("melt restore-proof --dir /var/backups"),
            ["melt", "restore-proof", "--dir", "/var/backups"]
        );
        assert_eq!(words("  a   b\tc\n"), ["a", "b", "c"]);
        assert_eq!(
            words(r#"echo "hello world" x"#),
            ["echo", "hello world", "x"]
        );
        assert_eq!(
            words(r#"echo "a \"quoted\" \\ word""#),
            ["echo", r#"a "quoted" \ word"#]
        );
        assert_eq!(
            words(r#"echo """#),
            ["echo", ""],
            "an empty quoted word is a word"
        );
        assert_eq!(
            words(r#"a"b c"d"#),
            ["ab cd"],
            "quotes join with adjacent text"
        );
    }

    #[test]
    fn shell_syntax_is_just_text() {
        assert_eq!(words("echo a;rm -rf /"), ["echo", "a;rm", "-rf", "/"]);
        assert_eq!(
            words("echo $(id) `id` | cat && x > /etc/passwd"),
            [
                "echo",
                "$(id)",
                "`id`",
                "|",
                "cat",
                "&&",
                "x",
                ">",
                "/etc/passwd"
            ]
        );
        assert_eq!(words("ls *.rs ~ $HOME"), ["ls", "*.rs", "~", "$HOME"]);
        assert_eq!(
            words("echo 'single'"),
            ["echo", "'single'"],
            "single quotes are not special"
        );
    }

    #[test]
    fn malformed_commands_are_errors_not_guesses() {
        for bad in [
            "",
            "   ",
            "echo \"open",
            "echo \"a\\nb\"",
            "echo \"a\\",
            "a\0b",
        ] {
            assert!(split_command(bad).is_err(), "{bad:?}");
        }
    }
}
