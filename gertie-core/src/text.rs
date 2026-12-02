//! Character-safe text trimming, shared by every crate that cuts text
//! for a label, a card or an error line. Counts are in characters, so a
//! cut never lands inside a multi-byte one.

/// The first `limit` characters of `text`, borrowed.
pub fn prefix_chars(text: &str, limit: usize) -> &str {
    match text.char_indices().nth(limit) {
        Some((index, _)) => &text[..index],
        None => text,
    }
}

/// `text` in at most `limit` characters: unchanged when it fits, else
/// cut with a trailing `…` that counts toward the limit.
pub fn ellipsize(text: &str, limit: usize) -> String {
    if text.chars().nth(limit).is_none() {
        return text.to_string();
    }
    let mut out = prefix_chars(text, limit.saturating_sub(1)).to_string();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_land_on_characters_and_count_the_ellipsis() {
        assert_eq!(prefix_chars("héllo", 2), "hé");
        assert_eq!(prefix_chars("hi", 5), "hi");
        assert_eq!(ellipsize("hello", 5), "hello");
        assert_eq!(ellipsize("hello!", 5), "hell…");
        assert_eq!(ellipsize("ééééé!", 3).chars().count(), 3);
        assert_eq!(ellipsize("abc", 0), "…");
    }
}

/// The path a tool call's arguments name (`path` or `file_path`), read
/// from arguments still being streamed (#97): None until the value's
/// closing quote has arrived, so a half-written path is never shown.
pub fn partial_path(arguments: &str) -> Option<String> {
    for key in ["\"path\"", "\"file_path\""] {
        let Some(at) = arguments.find(key) else {
            continue;
        };
        let rest = arguments[at + key.len()..].trim_start();
        let rest = rest.strip_prefix(':')?.trim_start();
        let rest = rest.strip_prefix('"')?;
        let mut value = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => return Some(value),
                '\\' => match chars.next()? {
                    'n' => value.push('\n'),
                    't' => value.push('\t'),
                    other => value.push(other),
                },
                c => value.push(c),
            }
        }
        return None;
    }
    None
}

#[cfg(test)]
mod partial_path_tests {
    use super::partial_path;

    #[test]
    fn a_path_is_read_once_its_closing_quote_arrives() {
        assert_eq!(partial_path(r#"{"pa"#), None);
        assert_eq!(partial_path(r#"{"path": "src/ch"#), None);
        assert_eq!(
            partial_path(r#"{"path": "src/chat.rs", "old"#).as_deref(),
            Some("src/chat.rs")
        );
        assert_eq!(
            partial_path(r#"{"file_path":"a \"b\".rs"}"#).as_deref(),
            Some(r#"a "b".rs"#)
        );
        assert_eq!(partial_path(r#"{"command":"ls"}"#), None);
    }
}
