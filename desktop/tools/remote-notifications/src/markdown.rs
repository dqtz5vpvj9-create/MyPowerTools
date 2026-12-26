//! Minimal zero-dependency Markdown block and inline parser for rendering
//! notification previews and full detail views natively in CPUI.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Heading { level: u8, inlines: Vec<Inline> },
    Paragraph { inlines: Vec<Inline> },
    CodeBlock { lang: String, code: String },
    Quote { blocks: Vec<Block> },
    List { ordered: bool, items: Vec<ListItem> },
    Table { headers: Vec<Vec<Inline>>, rows: Vec<Vec<Vec<Inline>>> },
    Rule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    pub checked: Option<bool>,
    pub inlines: Vec<Inline>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inline {
    Text(String),
    Bold(String),
    Italic(String),
    Strike(String),
    Code(String),
    Link { label: String, url: String },
}

/// Parses Markdown text into structured blocks (HTML tags are treated literally,
/// matching `DisableHtml()` in the legacy Markdig pipeline).
pub fn parse_markdown(input: &str) -> Vec<Block> {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    parse_blocks(&lines)
}

fn parse_blocks(lines: &[&str]) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block (``` or ~~~)
        if let Some((fence_char, fence_len, lang)) = parse_fence_open(trimmed) {
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() {
                if is_fence_close(lines[i].trim(), fence_char, fence_len) {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            blocks.push(Block::CodeBlock {
                lang,
                code: code_lines.join("\n"),
            });
            continue;
        }

        // ATX Heading
        if let Some((level, content)) = parse_atx_heading(trimmed) {
            blocks.push(Block::Heading {
                level,
                inlines: parse_inlines(content),
            });
            i += 1;
            continue;
        }

        // Horizontal rule
        if is_rule(trimmed) {
            blocks.push(Block::Rule);
            i += 1;
            continue;
        }

        // Blockquote
        if trimmed.starts_with('>') {
            let mut quote_lines = Vec::new();
            while i < lines.len() {
                let qt = lines[i].trim_start();
                if let Some(rest) = qt.strip_prefix('>') {
                    let inner = rest.strip_prefix(' ').unwrap_or(rest);
                    quote_lines.push(inner);
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(Block::Quote {
                blocks: parse_blocks(&quote_lines),
            });
            continue;
        }

        // GFM table (header line + delimiter line)
        if i + 1 < lines.len()
            && line.contains('|')
            && is_table_delimiter(lines[i + 1].trim())
        {
            let headers: Vec<Vec<Inline>> = split_table_row(trimmed)
                .into_iter()
                .map(|cell| parse_inlines(cell))
                .collect();
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() {
                let rt = lines[i].trim();
                if rt.is_empty() || !rt.contains('|') {
                    break;
                }
                rows.push(
                    split_table_row(rt)
                        .into_iter()
                        .map(|cell| parse_inlines(cell))
                        .collect(),
                );
                i += 1;
            }
            blocks.push(Block::Table { headers, rows });
            continue;
        }

        // List (unordered or ordered, with optional task checkbox)
        if let Some((ordered, _, _)) = parse_list_item(line) {
            let mut items = Vec::new();
            while i < lines.len() {
                if let Some((item_ordered, checked, content)) = parse_list_item(lines[i]) {
                    if item_ordered != ordered {
                        break;
                    }
                    items.push(ListItem {
                        checked,
                        inlines: parse_inlines(content),
                    });
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(Block::List { ordered, items });
            continue;
        }

        // Paragraph: consume contiguous non-special lines
        let mut para_lines = vec![line.trim_end()];
        i += 1;
        while i < lines.len() {
            let next = lines[i];
            let nt = next.trim();
            if nt.is_empty()
                || parse_fence_open(nt).is_some()
                || parse_atx_heading(nt).is_some()
                || is_rule(nt)
                || nt.starts_with('>')
                || parse_list_item(next).is_some()
                || (i + 1 < lines.len()
                    && next.contains('|')
                    && is_table_delimiter(lines[i + 1].trim()))
            {
                break;
            }
            para_lines.push(next.trim_end());
            i += 1;
        }
        blocks.push(Block::Paragraph {
            inlines: parse_inlines(&para_lines.join("\n")),
        });
    }

    blocks
}

/// Converts Markdown into clean plain text suitable for compact single/multi-line previews.
pub fn to_plain_preview(input: &str) -> String {
    let blocks = parse_markdown(input);
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            Block::Heading { inlines, .. } | Block::Paragraph { inlines } => {
                parts.push(inlines_plain(&inlines));
            }
            Block::CodeBlock { code, .. } => {
                let first = code.lines().next().unwrap_or("");
                if !first.trim().is_empty() {
                    parts.push(format!("`{}`", first.trim()));
                }
            }
            Block::Quote { blocks } => {
                for inner in blocks {
                    if let Block::Paragraph { inlines } = inner {
                        parts.push(format!("> {}", inlines_plain(&inlines)));
                    }
                }
            }
            Block::List { items, .. } => {
                for item in items {
                    parts.push(format!("• {}", inlines_plain(&item.inlines)));
                }
            }
            Block::Table { headers, .. } => {
                let h: Vec<String> = headers.iter().map(|c| inlines_plain(c)).collect();
                parts.push(h.join(" | "));
            }
            Block::Rule => {}
        }
    }
    parts.join("\n").trim().to_owned()
}

pub fn inlines_plain(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        match inline {
            Inline::Text(s)
            | Inline::Bold(s)
            | Inline::Italic(s)
            | Inline::Strike(s)
            | Inline::Code(s) => out.push_str(s),
            Inline::Link { label, .. } => out.push_str(label),
        }
    }
    out
}

/// Parses inline emphasis, strikethrough, inline code, and `[label](url)` links.
pub fn parse_inlines(input: &str) -> Vec<Inline> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut i = 0;

    let flush = |buf: &mut String, out: &mut Vec<Inline>| {
        if !buf.is_empty() {
            out.push(Inline::Text(std::mem::take(buf)));
        }
    };

    while i < input.len() {
        let rest = &input[i..];

        // Inline code: `...`
        if rest.starts_with('`') {
            let after = &rest[1..];
            if let Some(end) = after.find('`') {
                flush(&mut buf, &mut out);
                out.push(Inline::Code(after[..end].to_owned()));
                i += 1 + end + 1;
                continue;
            }
        }

        // Link: [label](http://... or https://...)
        if rest.starts_with('[')
            && let Some(close_bracket) = rest[1..].find(']')
        {
            let label = &rest[1..1 + close_bracket];
            let after_bracket = &rest[1 + close_bracket + 1..];
            if let Some(after_paren) = after_bracket.strip_prefix('(')
                && let Some(close_paren) = after_paren.find(')')
            {
                let url = after_paren[..close_paren].trim();
                flush(&mut buf, &mut out);
                out.push(Inline::Link {
                    label: label.to_owned(),
                    url: url.to_owned(),
                });
                i += 1 + close_bracket + 1 + 1 + close_paren + 1;
                continue;
            }
        }

        // Bold: **...** or __...__
        if (rest.starts_with("**") || rest.starts_with("__")) && rest.len() > 4 {
            let delim = &rest[..2];
            if let Some(end) = rest[2..].find(delim)
                && end > 0
            {
                flush(&mut buf, &mut out);
                out.push(Inline::Bold(rest[2..2 + end].to_owned()));
                i += 2 + end + 2;
                continue;
            }
        }

        // Strikethrough: ~~...~~
        if rest.starts_with("~~") && rest.len() > 4
            && let Some(end) = rest[2..].find("~~")
            && end > 0
        {
            flush(&mut buf, &mut out);
            out.push(Inline::Strike(rest[2..2 + end].to_owned()));
            i += 2 + end + 2;
            continue;
        }

        // Italic: *...*
        if rest.starts_with('*') && !rest.starts_with("**") && rest.len() > 2
            && let Some(end) = rest[1..].find('*')
            && end > 0
            && !rest[1..1 + end].starts_with(' ')
        {
            flush(&mut buf, &mut out);
            out.push(Inline::Italic(rest[1..1 + end].to_owned()));
            i += 1 + end + 1;
            continue;
        }

        // Bare HTTP(S) URL
        if (rest.starts_with("https://") || rest.starts_with("http://"))
            && let Some(end) = rest.find(|c: char| {
                c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"' | '\'')
            }).or(Some(rest.len()))
        {
            let raw_url = &rest[..end];
            let trimmed_url = raw_url.trim_end_matches(|c| matches!(c, '.' | ',' | ';' | ':'));
            if trimmed_url.len() > 8 {
                flush(&mut buf, &mut out);
                out.push(Inline::Link {
                    label: trimmed_url.to_owned(),
                    url: trimmed_url.to_owned(),
                });
                i += trimmed_url.len();
                continue;
            }
        }

        let ch = rest.chars().next().unwrap_or(' ');
        buf.push(ch);
        i += ch.len_utf8();
    }

    flush(&mut buf, &mut out);
    out
}

fn parse_fence_open(trimmed: &str) -> Option<(char, usize, String)> {
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == ch).count();
    if count >= 3 {
        Some((ch, count, trimmed[count..].trim().to_owned()))
    } else {
        None
    }
}

fn is_fence_close(trimmed: &str, fence_char: char, fence_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == fence_char).count();
    count >= fence_len && trimmed[count..].trim().is_empty()
}

fn parse_atx_heading(trimmed: &str) -> Option<(u8, &str)> {
    let level = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&level) {
        let rest = &trimmed[level..];
        if rest.starts_with(' ') || rest.is_empty() {
            return Some((level as u8, rest.trim()));
        }
    }
    None
}

fn is_rule(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    compact.len() >= 3
        && (compact.chars().all(|c| c == '-')
            || compact.chars().all(|c| c == '*')
            || compact.chars().all(|c| c == '_'))
}

fn parse_list_item(line: &str) -> Option<(bool, Option<bool>, &str)> {
    let trimmed = line.trim_start();
    let (ordered, rest) = if let Some(r) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
    {
        (false, r)
    } else {
        let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0
            && let Some(after) = trimmed[digits..].strip_prefix(". ")
        {
            (true, after)
        } else {
            return None;
        }
    };

    if let Some(r) = rest.strip_prefix("[x] ").or_else(|| rest.strip_prefix("[X] ")) {
        Some((ordered, Some(true), r))
    } else if let Some(r) = rest.strip_prefix("[ ] ") {
        Some((ordered, Some(false), r))
    } else {
        Some((ordered, None, rest))
    }
}

fn is_table_delimiter(trimmed: &str) -> bool {
    let cells = split_table_row(trimmed);
    !cells.is_empty()
        && cells.iter().all(|cell| {
            let c = cell.trim().trim_start_matches(':').trim_end_matches(':');
            !c.is_empty() && c.chars().all(|ch| ch == '-')
        })
}

fn split_table_row(line: &str) -> Vec<&str> {
    let stripped = line.trim().trim_start_matches('|').trim_end_matches('|');
    stripped.split('|').map(str::trim).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_code_lists_quotes_and_tables() {
        let md = "\
# Report

Hello **world** with `code` and [link](https://example.com).

> Quoted line

- [x] Done
- [ ] Todo

```rust
let x = 1;
```

| Col A | Col B |
| --- | --- |
| 1 | 2 |

---
";
        let blocks = parse_markdown(md);
        assert!(matches!(blocks[0], Block::Heading { level: 1, .. }));
        assert!(matches!(blocks[1], Block::Paragraph { .. }));
        assert!(matches!(blocks[2], Block::Quote { .. }));
        assert!(matches!(blocks[3], Block::List { ordered: false, .. }));
        assert!(matches!(blocks[4], Block::CodeBlock { .. }));
        assert!(matches!(blocks[5], Block::Table { .. }));
        assert!(matches!(blocks[6], Block::Rule));

        let plain = to_plain_preview(md);
        assert!(plain.contains("Hello world with code and link."));
        assert!(plain.contains("• Done"));
    }

    #[test]
    fn html_stays_literal_not_executed() {
        let blocks = parse_markdown("<script>alert(1)</script>");
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            Block::Paragraph { inlines } => {
                assert_eq!(inlines_plain(inlines), "<script>alert(1)</script>");
            }
            other => panic!("unexpected block: {other:?}"),
        }
    }
}
