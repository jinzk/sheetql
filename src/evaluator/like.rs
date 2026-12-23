/// A `LIKE` pattern compiled once and reused across rows.
#[derive(Debug, Clone)]
pub(crate) struct LikePattern {
    pattern: String,
    tokens: Vec<Token>,
    has_escape: bool,
}

impl LikePattern {
    pub(crate) fn new(pattern: &str, escape: Option<char>) -> Self {
        Self {
            pattern: pattern.to_string(),
            tokens: tokenize(pattern, escape),
            has_escape: escape.is_some(),
        }
    }

    pub(crate) fn matches(&self, text: &str, case_insensitive: bool) -> bool {
        // Common patterns (exact, `prefix%`, `%suffix`, `%middle%`) are matched
        // directly without touching the token list, which keeps per-row
        // evaluation allocation free for the shapes that appear in almost
        // every query. Escaped patterns need the token list.
        if !self.has_escape
            && let Some(matched) = match_simple_pattern(text, &self.pattern, case_insensitive)
        {
            return matched;
        }
        match_tokens(text, &self.tokens, case_insensitive)
    }
}

/// Match `text` against a `LIKE` pattern (`%` any run, `_` one character),
/// optionally case-insensitively and with an escape character.
pub fn like_match(text: &str, pattern: &str, case_insensitive: bool, escape: Option<char>) -> bool {
    if escape.is_none()
        && let Some(matched) = match_simple_pattern(text, pattern, case_insensitive)
    {
        return matched;
    }
    LikePattern::new(pattern, escape).matches(text, case_insensitive)
}

#[derive(Debug, Clone)]
enum Token {
    Percent,
    Underscore,
    Literal(char),
}

fn tokenize(pattern: &str, escape: Option<char>) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if Some(c) == escape {
            if let Some(next) = chars.next() {
                tokens.push(Token::Literal(next));
            }
            // A trailing escape character with nothing after it is ignored.
        } else if c == '%' {
            tokens.push(Token::Percent);
        } else if c == '_' {
            tokens.push(Token::Underscore);
        } else {
            tokens.push(Token::Literal(c));
        }
    }
    tokens
}

/// Fast paths for patterns made only of literals and `%` wildcards. Returns
/// `None` when the pattern needs the general matcher (`_` or escapes).
fn match_simple_pattern(text: &str, pattern: &str, case_insensitive: bool) -> Option<bool> {
    if pattern.contains('_') {
        return None;
    }
    let mut parts = pattern.split('%');
    let first = parts.next().unwrap_or_default();
    match (parts.next(), parts.next()) {
        (None, _) => Some(text_eq(text, first, case_insensitive)),
        (Some(tail), None) => {
            if first.is_empty() {
                Some(ends_with(text, tail, case_insensitive))
            } else {
                Some(match strip_prefix(text, first, case_insensitive) {
                    Some(remaining) => ends_with(remaining, tail, case_insensitive),
                    None => false,
                })
            }
        }
        (Some(middle), Some(tail)) if first.is_empty() && tail.is_empty() => {
            Some(middle.is_empty() || contains(text, middle, case_insensitive))
        }
        _ => None,
    }
}

/// Greedy wildcard matching with backtracking to the last `%`. Runs over
/// `&str` slices, so matching never allocates. Worst case is O(text * pattern),
/// the same as the dynamic-programming formulation, but the typical case is
/// linear in the text length.
fn match_tokens(text: &str, tokens: &[Token], case_insensitive: bool) -> bool {
    let mut remaining = text;
    let mut token_index = 0;
    let mut star: Option<(usize, &str)> = None;

    loop {
        let step = match tokens.get(token_index) {
            Some(Token::Literal(expected)) => match remaining.chars().next() {
                Some(actual) if chars_eq(actual, *expected, case_insensitive) => {
                    Step::Consume(actual.len_utf8())
                }
                _ => Step::Fail,
            },
            Some(Token::Underscore) => match remaining.chars().next() {
                Some(actual) => Step::Consume(actual.len_utf8()),
                None => Step::Fail,
            },
            Some(Token::Percent) => Step::Star,
            None if remaining.is_empty() => return true,
            None => Step::Fail,
        };
        match step {
            Step::Consume(length) => {
                remaining = &remaining[length..];
                token_index += 1;
            }
            Step::Star => {
                star = Some((token_index + 1, remaining));
                token_index += 1;
            }
            Step::Fail => {
                // Let the last `%` swallow one more character and retry from
                // the token after it.
                let Some((star_token, star_text)) = star else {
                    return false;
                };
                let Some(consumed) = star_text.chars().next() else {
                    return false;
                };
                let advanced = &star_text[consumed.len_utf8()..];
                star = Some((star_token, advanced));
                remaining = advanced;
                token_index = star_token;
            }
        }
    }
}

enum Step {
    Consume(usize),
    Star,
    Fail,
}

fn chars_eq(actual: char, expected: char, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return actual == expected;
    }
    if actual.is_ascii() && expected.is_ascii() {
        actual.eq_ignore_ascii_case(&expected)
    } else {
        actual.to_lowercase().eq(expected.to_lowercase())
    }
}

fn text_eq(text: &str, other: &str, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return text == other;
    }
    if text.is_ascii() && other.is_ascii() {
        return text.eq_ignore_ascii_case(other);
    }
    text.chars()
        .flat_map(|c| c.to_lowercase())
        .eq(other.chars().flat_map(|c| c.to_lowercase()))
}

fn strip_prefix<'a>(text: &'a str, prefix: &str, case_insensitive: bool) -> Option<&'a str> {
    if !case_insensitive {
        return text.strip_prefix(prefix);
    }
    let mut remaining = text;
    for expected in prefix.chars() {
        let actual = remaining.chars().next()?;
        if !chars_eq(actual, expected, true) {
            return None;
        }
        remaining = &remaining[actual.len_utf8()..];
    }
    Some(remaining)
}

fn starts_with(text: &str, prefix: &str, case_insensitive: bool) -> bool {
    strip_prefix(text, prefix, case_insensitive).is_some()
}

fn ends_with(text: &str, suffix: &str, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return text.ends_with(suffix);
    }
    let mut text_chars = text.chars().rev();
    suffix.chars().rev().all(|expected| {
        text_chars
            .next()
            .is_some_and(|actual| chars_eq(actual, expected, true))
    })
}

fn contains(text: &str, needle: &str, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return text.contains(needle);
    }
    let Some(first) = needle.chars().next() else {
        return true;
    };
    let mut remaining = text;
    while let Some(actual) = remaining.chars().next() {
        if chars_eq(actual, first, true) && starts_with(remaining, needle, true) {
            return true;
        }
        remaining = &remaining[actual.len_utf8()..];
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_match_trailing_escape_is_ignored() {
        assert!(like_match("abc", "abc!", false, Some('!')));
        assert!(!like_match("abcd", "abc!", false, Some('!')));
    }

    #[test]
    fn like_match_escape_can_quote_wildcards() {
        assert!(like_match("a%b", "a!%b", false, Some('!')));
        assert!(like_match("a_b", "a!_b", false, Some('!')));
        assert!(!like_match("axb", "a!%b", false, Some('!')));
        assert!(!like_match("axb", "a!_b", false, Some('!')));
    }

    #[test]
    fn like_match_double_escape_quotes_the_escape() {
        assert!(like_match("a!b", "a!!b", false, Some('!')));
        assert!(!like_match("axb", "a!!b", false, Some('!')));
    }

    #[test]
    fn like_match_underscore_matches_one_unicode_character() {
        assert!(like_match("aé", "a_", false, None));
        assert!(like_match("日本", "__", false, None));
        assert!(!like_match("日本語", "__", false, None));
    }

    #[test]
    fn like_match_percent_matches_empty_and_wildcards_only() {
        assert!(like_match("", "%", false, None));
        assert!(like_match("ab", "%", false, None));
        assert!(like_match("ab", "a%b", false, None));
        assert!(like_match("anything", "%%%", false, None));
        assert!(like_match("anything", "a%g", false, None));
    }

    #[test]
    fn like_match_fast_paths_agree_with_general_matcher() {
        // Exact, prefix, suffix and contains shapes.
        assert!(like_match("hello", "hello", false, None));
        assert!(!like_match("hello", "hell", false, None));
        assert!(like_match("hello", "he%", false, None));
        assert!(!like_match("hello", "ho%", false, None));
        assert!(like_match("hello", "%llo", false, None));
        assert!(!like_match("hello", "%ll", false, None));
        assert!(like_match("hello", "%ell%", false, None));
        assert!(!like_match("hello", "%ellx%", false, None));
        assert!(like_match("hello", "h%o", false, None));
        assert!(!like_match("hello", "h%x", false, None));
    }

    #[test]
    fn like_match_backtracks_across_several_percents() {
        assert!(like_match("abcabc", "a%c", false, None));
        assert!(like_match("abcabc", "%b%b%", false, None));
        assert!(like_match("axbxb", "%b%b", false, None));
        assert!(!like_match("axbxc", "%b%b", false, None));
        assert!(like_match("mississippi", "m%ss%pp%", false, None));
    }

    #[test]
    fn like_match_case_insensitive_handles_unicode() {
        assert!(like_match("ABC", "abc", true, None));
        assert!(like_match("ÄBC", "äbc", true, None));
        assert!(!like_match("ABC", "abc", false, None));
        assert!(like_match("Hello World", "%WORLD", true, None));
        assert!(like_match("Hello World", "hello%", true, None));
        assert!(like_match("Hello World", "%o W%", true, None));
    }
}
