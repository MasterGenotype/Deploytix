//! Helpers for the places that still build shell command lines
//! (`run_in_chroot` takes one string and runs it with `bash -c`).

/// Quote `s` as one POSIX shell word: wrap it in single quotes and turn each
/// embedded `'` into `'\''`. The result is inert whatever `s` contains.
pub fn quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./_-".contains(&b))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Quote every word and join with spaces.
pub fn quote_all<S: AsRef<str>>(words: &[S]) -> String {
    words
        .iter()
        .map(|w| quote(w.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `name` is a valid user or group name for shadow-utils' default
/// `NAME_REGEX`: starts with a lowercase letter or `_`, then lowercase
/// letters, digits, `_` or `-`, at most 32 characters. (The trailing `$`
/// useradd also accepts is for Samba machine accounts and is refused here.)
pub fn is_valid_account_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    match bytes.first() {
        Some(b) if b.is_ascii_lowercase() || *b == b'_' => {}
        _ => return false,
    }
    bytes.len() <= 32
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_leaves_plain_words_alone() {
        assert_eq!(quote("paru-bin"), "paru-bin");
        assert_eq!(quote("/var/tmp/x"), "/var/tmp/x");
    }

    #[test]
    fn quote_neutralises_metacharacters() {
        assert_eq!(quote("x; rm -rf /"), "'x; rm -rf /'");
        assert_eq!(quote("it's"), "'it'\\''s'");
        assert_eq!(quote(""), "''");
        assert_eq!(quote_all(&["a", "b c"]), "a 'b c'");
    }

    #[test]
    fn account_names() {
        for ok in ["jamjam", "_svc", "user-1", "a_b"] {
            assert!(is_valid_account_name(ok), "{ok}");
        }
        for bad in [
            "",
            "Root",
            "1user",
            "-x",
            "a b",
            "a;b",
            "a$(id)",
            "x`id`",
            "a\nb",
            "a$",
            "abcdefghijklmnopqrstuvwxyzabcdefg",
        ] {
            assert!(!is_valid_account_name(bad), "{bad:?}");
        }
    }
}
