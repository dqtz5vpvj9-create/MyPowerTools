//! Unicode, fullwidth-ASCII, word-boundary, and fuzzy subsequence search scoring.
//!
//! Mirrors `ToolSearchMatcher.cs` ranking while adding restrained subsequence fuzzy matching so
//! both multi-word queries (including CJK) and compact keyboard queries rank predictably.

/// Normalizes text for case-insensitive, fullwidth-tolerant, separator-folded search.
///
/// Maps fullwidth ASCII (`！`..`～`) to ASCII, ideographic space (`　`) to space, lowercases
/// characters, and collapses whitespace and `-`, `_`, `/`, `.`, `:`, `·` separators into single
/// ASCII spaces.
pub fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = true;
    for ch in text.chars() {
        let mapped = match ch {
            '\u{3000}' => ' ',
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(ch as u32 - 0xfee0).unwrap_or(ch),
            other => other,
        };
        if mapped.is_whitespace() || matches!(mapped, '-' | '_' | '/' | '.' | ':' | '·') {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            for lower in mapped.to_lowercase() {
                out.push(lower);
            }
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Returns a relevance score for `query` against `title`, `id`, and optional `metadata`,
/// or `None` when the item does not match.
///
/// Higher scores indicate stronger matches:
/// - `100`: exact normalized phrase match on `title` or `id`
/// - `80`: prefix match on `title` or `id`
/// - `60`: every query word appears in `title` or `id`
/// - `40`: every query word appears across the combined metadata haystack
/// - `10..=55`: fuzzy subsequence match on `title` or `id`
pub fn score(query: &str, title: &str, id: &str, metadata: &[&str]) -> Option<i32> {
    let phrase = normalize(query);
    if phrase.is_empty() {
        return Some(0);
    }

    let name = normalize(title);
    let identifier = normalize(id);
    let words: Vec<&str> = phrase.split(' ').filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        return Some(0);
    }

    let mut haystack = String::with_capacity(name.len() + identifier.len() + 32);
    haystack.push_str(&name);
    haystack.push(' ');
    haystack.push_str(&identifier);
    for piece in metadata {
        let norm = normalize(piece);
        if !norm.is_empty() {
            haystack.push(' ');
            haystack.push_str(&norm);
        }
    }

    if words.iter().all(|w| haystack.contains(w)) {
        if name == phrase || identifier == phrase {
            return Some(100);
        }
        if name.starts_with(&phrase) || identifier.starts_with(&phrase) {
            return Some(80);
        }
        if words
            .iter()
            .all(|w| name.contains(w) || identifier.contains(w))
        {
            return Some(60);
        }
        return Some(40);
    }

    // Fallback: ordered fuzzy subsequence match on title, identifier, or compact query.
    let compact_query: String = phrase.chars().filter(|c| !c.is_whitespace()).collect();
    if compact_query.chars().count() < 2 {
        return None;
    }

    let best_title = fuzzy_subsequence(&compact_query, &name);
    let best_id = fuzzy_subsequence(&compact_query, &identifier);
    best_title.max(best_id)
}

/// Computes a bounded fuzzy subsequence score (`10..=55`) if every character of `needle` occurs
/// in order inside `haystack`. Gives higher weight to word starts and consecutive runs.
fn fuzzy_subsequence(needle: &str, haystack: &str) -> Option<i32> {
    let q: Vec<char> = needle.chars().collect();
    if q.is_empty() || haystack.is_empty() {
        return None;
    }

    let mut qi = 0usize;
    let mut consecutive = 0i32;
    let mut bonus = 0i32;
    let mut prev_matched = false;
    let mut prev_ch = ' ';
    let mut first_match: Option<usize> = None;
    let mut last_match = 0usize;

    for (hi, hc) in haystack.chars().enumerate() {
        if qi < q.len() && hc == q[qi] {
            if first_match.is_none() {
                first_match = Some(hi);
            }
            last_match = hi;
            if prev_matched {
                consecutive += 1;
                bonus += 4 + consecutive.min(4);
            } else {
                consecutive = 0;
            }
            if hi == 0 || prev_ch == ' ' {
                bonus += 6;
            }
            qi += 1;
            prev_matched = true;
        } else {
            prev_matched = false;
            consecutive = 0;
        }
        prev_ch = hc;
    }

    if qi != q.len() {
        return None;
    }

    let span = (last_match - first_match.unwrap_or(0) + 1) as i32;
    let qlen = q.len() as i32;
    // Reject overly sparse matches across long strings.
    if qlen <= 2 && span > qlen * 4 {
        return None;
    }
    if span > qlen * 6 + 6 {
        return None;
    }

    let tightness = ((qlen * 10) / span.max(1)).clamp(0, 12);
    let raw = 12 + bonus + tightness - (span - qlen).min(18) / 2;
    Some(raw.clamp(10, 55))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_fullwidth_and_separators() {
        assert_eq!(normalize("Ｃｔｒｌ＋Ｋ"), "ctrl+k");
        assert_eq!(normalize("shell.shortcuts-open/v1"), "shell shortcuts open v1");
        assert_eq!(normalize("键盘　快捷键"), "键盘 快捷键");
    }

    #[test]
    fn ranks_exact_prefix_word_metadata_and_fuzzy() {
        let exact = score("settings", "Settings", "shell.settings", &[]).unwrap();
        let prefix = score("set", "Settings", "shell.settings", &[]).unwrap();
        let id = score("shell open", "Open Shell", "shell.open", &[]).unwrap();
        let words = score("shell open", "Open Shell", "app.launch", &[]).unwrap();
        let meta = score("快捷键", "Keyboard shortcuts", "shell.shortcuts.open", &["键盘 快捷键"]).unwrap();
        let fuzzy = score("kbs", "Keyboard shortcuts", "shell.shortcuts.open", &[]).unwrap();

        assert_eq!(exact, 100);
        assert_eq!(id, 100);
        assert_eq!(prefix, 80);
        assert_eq!(words, 60);
        assert_eq!(meta, 40);
        assert!((10..=55).contains(&fuzzy));
        assert!(score("zzz", "Keyboard shortcuts", "shell.shortcuts.open", &[]).is_none());
    }

    #[test]
    fn empty_query_returns_zero() {
        assert_eq!(score("   ", "Any", "any.id", &[]), Some(0));
    }

    #[test]
    fn chinese_and_fuzzy_edge_cases() {
        assert_eq!(
            score("快捷", "快捷键设置", "shell.shortcuts.open", &[]),
            Some(80)
        );
        assert_eq!(
            score("输入法　管理", "输入法管理", "ime-manager", &[]),
            Some(60)
        );
        assert!(score("快设", "快捷键设置", "shell.shortcuts.open", &[]).is_some());
        assert!(score("q", "Keyboard shortcuts", "shell.shortcuts.open", &[]).is_none());
        assert!(score("ks", "Keyboard with a very long unrelated title string", "a.b.c", &[]).is_none());
        assert_eq!(normalize("１２３　ＡＢＣ"), "123 abc");
    }
}
