//! Small, dependency-free text helpers shared by adapters.

/// URL/file-system safe slug: lowercase ASCII alphanumerics separated by single dashes.
pub fn slugify(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut dash = false;
    for ch in input.chars() {
        let mapped = match ch {
            'a'..='z' | '0'..='9' => Some(ch),
            'A'..='Z' => Some(ch.to_ascii_lowercase()),
            _ => transliterate(ch),
        };
        match mapped {
            Some(c) => {
                out.push(c);
                dash = false;
            }
            None if !dash && !out.is_empty() => {
                out.push('-');
                dash = true;
            }
            None => {}
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out.truncate(80);
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "item".to_owned()
    } else {
        out
    }
}

fn transliterate(ch: char) -> Option<char> {
    Some(match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'À' | 'Á' | 'Â' | 'Ä' => 'a',
        'ç' | 'Ç' => 'c',
        'è' | 'é' | 'ê' | 'ë' | 'È' | 'É' | 'ə' | 'Ə' => 'e',
        'ğ' | 'Ğ' => 'g',
        'ì' | 'í' | 'î' | 'ï' | 'ı' | 'İ' => 'i',
        'ñ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'Ö' | 'Ó' => 'o',
        'ş' | 'Ş' | 'ß' => 's',
        'ù' | 'ú' | 'û' | 'ü' | 'Ü' => 'u',
        'ý' | 'ÿ' => 'y',
        _ => return None,
    })
}

/// Initials for avatar placeholders ("Ada Lovelace" → "AL").
pub fn initials(name: &str) -> String {
    let parts: Vec<&str> = name.split_whitespace().collect();
    let pick = match parts.as_slice() {
        [] => vec![],
        [one] => vec![*one],
        [first, .., last] => vec![*first, *last],
    };
    pick.iter().filter_map(|p| p.chars().next()).flat_map(char::to_uppercase).collect()
}

/// Greedy word wrap by character count, limited to `max_lines`; overflow is marked with "…".
pub fn wrap(text: &str, width: usize, max_lines: usize) -> Vec<String> {
    let width = width.max(1);
    let max_lines = max_lines.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut truncated = false;

    let words = text.split_whitespace().flat_map(|w| split_long(w, width));
    for word in words {
        let needed =
            if current.is_empty() { word.chars().count() } else { current.chars().count() + 1 + word.chars().count() };
        if needed <= width {
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(&word);
        } else {
            lines.push(std::mem::take(&mut current));
            current.push_str(&word);
            if lines.len() == max_lines {
                truncated = true;
                break;
            }
        }
    }
    if !truncated && !current.is_empty() {
        lines.push(current);
    }
    if truncated {
        if let Some(last) = lines.last_mut() {
            let mut chars: Vec<char> = last.chars().collect();
            while chars.len() + 1 > width && !chars.is_empty() {
                chars.pop();
            }
            while chars.last().is_some_and(|c| c.is_whitespace() || matches!(c, ',' | '.' | ';' | ':')) {
                chars.pop();
            }
            *last = chars.into_iter().collect::<String>() + "…";
        }
    }
    lines
}

fn split_long(word: &str, width: usize) -> Vec<String> {
    let chars: Vec<char> = word.chars().collect();
    if chars.len() <= width {
        return vec![word.to_owned()];
    }
    chars.chunks(width).map(|c| c.iter().collect()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_handles_unicode_and_symbols() {
        assert_eq!(slugify("Talk #1: Rust & Ünicode Şəhər!"), "talk-1-rust-unicode-seher");
        assert_eq!(slugify("***"), "item");
    }

    #[test]
    fn initials_from_names() {
        assert_eq!(initials("Ada Lovelace"), "AL");
        assert_eq!(initials("Ada Byron King Lovelace"), "AL");
        assert_eq!(initials("cher"), "C");
        assert_eq!(initials("  "), "");
    }

    #[test]
    fn wrap_respects_width_and_lines() {
        let lines = wrap("the quick brown fox jumps over the lazy dog", 10, 10);
        assert_eq!(lines, vec!["the quick", "brown fox", "jumps over", "the lazy", "dog"]);
        let lines = wrap("the quick brown fox jumps over the lazy dog", 10, 2);
        assert_eq!(lines.len(), 2);
        assert!(lines[1].ends_with('…'));
        assert!(lines.iter().all(|l| l.chars().count() <= 10));
    }

    #[test]
    fn wrap_splits_very_long_words() {
        let lines = wrap("abcdefghijkl", 5, 5);
        assert_eq!(lines, vec!["abcde", "fghij", "kl"]);
    }
}
