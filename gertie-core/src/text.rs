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

/// The keys whose value says what a call is about, in the order a
/// writing call is described by (#97): a file, a command, a search, a
/// page.
pub const DETAIL_KEYS: [&str; 6] = ["path", "file_path", "command", "pattern", "query", "url"];

/// The first detail a tool call's arguments name, read from arguments
/// still being streamed (#97): the key and its value, once the value's
/// closing quote has arrived, so a half-written one is never shown.
pub fn partial_detail(arguments: &str) -> Option<(String, String)> {
    DETAIL_KEYS.iter().find_map(|key| {
        let quoted = format!("\"{key}\"");
        let at = arguments.find(&quoted)?;
        let rest = arguments[at + quoted.len()..].trim_start();
        let rest = rest.strip_prefix(':')?.trim_start();
        let rest = rest.strip_prefix('"')?;
        let mut value = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => return Some((key.to_string(), value)),
                '\\' => match chars.next()? {
                    'n' => value.push('\n'),
                    't' => value.push('\t'),
                    other => value.push(other),
                },
                c => value.push(c),
            }
        }
        None
    })
}

#[cfg(test)]
mod partial_detail_tests {
    use super::partial_detail;

    fn detail(key: &str, value: &str) -> Option<(String, String)> {
        Some((key.into(), value.into()))
    }

    #[test]
    fn a_detail_is_read_once_its_closing_quote_arrives() {
        assert_eq!(partial_detail(r#"{"pa"#), None);
        assert_eq!(partial_detail(r#"{"path": "src/ch"#), None);
        assert_eq!(
            partial_detail(r#"{"path": "src/chat.rs", "old"#),
            detail("path", "src/chat.rs")
        );
        assert_eq!(
            partial_detail(r#"{"file_path":"a \"b\".rs"}"#),
            detail("file_path", r#"a "b".rs"#)
        );
        assert_eq!(
            partial_detail(r#"{"command":"cargo test"}"#),
            detail("command", "cargo test")
        );
        assert_eq!(partial_detail(r#"{"pattern":"fn ma"#), None);
        assert_eq!(partial_detail(r#"{"content":"x"}"#), None);
    }
}
