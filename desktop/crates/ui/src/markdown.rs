//! Self-contained, bounded, safe Markdown parser and CPUI renderer.
//!
//! Supported features:
//! - ATX (`#`..`######`) and Setext (`===` / `---`) headings
//! - Paragraphs with soft line joining and hard line breaks (`  \n` or trailing `\`)
//! - Inline bold (`**`, `__`), italic (`*`, `_`), strikethrough (`~~`), inline code spans
//!   (including multi-backtick fences), and backslash escapes
//! - Safe links (`http://`, `https://`, `mailto:`) validated by [`sanitize_url`]; unsafe schemes
//!   (such as `javascript:`, `vbscript:`, `data:`, `file:`) are rendered as non-clickable text
//!   with an optional notice and never opened
//! - Images degraded safely to text or safe links (no network fetches)
//! - Fenced code blocks (`` ``` `` or `~~~`) with language badge and copy action
//! - Blockquotes (nested up to [`MAX_MARKDOWN_NESTING`])
//! - Unordered, ordered, and GFM task lists (`- [ ]`, `- [x]`) with nesting
//! - GFM pipe tables with column alignment (`:---`, `:---:`, `---:`), inline formatting, and
//!   escaped pipe handling
//! - Horizontal thematic breaks

use cpui::{Align, IconName, RichTextUi, Sizing, Style, Ui};

use crate::tokens::{Palette, palette_of, radius, typography};

/// Maximum recursion depth for blockquotes, nested lists, and nested inline formatting.
pub const MAX_MARKDOWN_NESTING: usize = 8;

/// Allowed URL schemes for clickable Markdown links.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SafeUrlKind {
    /// `http://` link.
    Http,
    /// `https://` link.
    Https,
    /// `mailto:` link.
    Mailto,
}

/// A validated external URL permitted for clickable rendering.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SafeUrl {
    raw: String,
    kind: SafeUrlKind,
}

impl SafeUrl {
    /// Returns the trimmed, validated URL string.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Returns the validated URL scheme kind.
    pub const fn kind(&self) -> SafeUrlKind {
        self.kind
    }
}

/// Validates a Markdown link destination, accepting only well-formed `http://`, `https://`, and
/// `mailto:` URLs without control characters, embedded whitespace, or backslashes.
pub fn sanitize_url(raw: &str) -> Option<SafeUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace() || c == '\\')
    {
        return None;
    }
    let colon = trimmed.find(':')?;
    let scheme = &trimmed[..colon];
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let rest = &trimmed[colon + 1..];

    if scheme.eq_ignore_ascii_case("https") {
        let after_slashes = rest.strip_prefix("//")?;
        if !has_non_empty_authority(after_slashes) {
            return None;
        }
        return Some(SafeUrl {
            raw: trimmed.to_owned(),
            kind: SafeUrlKind::Https,
        });
    }
    if scheme.eq_ignore_ascii_case("http") {
        let after_slashes = rest.strip_prefix("//")?;
        if !has_non_empty_authority(after_slashes) {
            return None;
        }
        return Some(SafeUrl {
            raw: trimmed.to_owned(),
            kind: SafeUrlKind::Http,
        });
    }
    if scheme.eq_ignore_ascii_case("mailto") {
        if rest.is_empty() || rest.starts_with('/') {
            return None;
        }
        return Some(SafeUrl {
            raw: trimmed.to_owned(),
            kind: SafeUrlKind::Mailto,
        });
    }
    None
}

fn has_non_empty_authority(after_slashes: &str) -> bool {
    let end = after_slashes
        .find(['/', '?', '#'])
        .unwrap_or(after_slashes.len());
    let authority = &after_slashes[..end];
    !authority.is_empty() && authority != "." && authority != ".."
}

fn extract_blocked_scheme(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_whitespace())
        .collect();
    if let Some(colon) = cleaned.find(':') {
        let prefix: String = cleaned[..colon]
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            .take(24)
            .collect();
        if !prefix.is_empty() {
            return prefix.to_ascii_lowercase();
        }
    }
    "unsafe".to_owned()
}

/// Column alignment for a GFM table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TableAlignment {
    /// Left-aligned (`---` or `:---`).
    #[default]
    Left,
    /// Center-aligned (`:---:`).
    Center,
    /// Right-aligned (`---:`).
    Right,
}

impl TableAlignment {
    const fn to_cpui_align(self) -> Align {
        match self {
            TableAlignment::Left => Align::Start,
            TableAlignment::Center => Align::Center,
            TableAlignment::Right => Align::End,
        }
    }
}

/// Parsed Markdown document.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MarkdownDoc {
    /// Top-level block nodes in source order.
    pub blocks: Vec<MarkdownBlock>,
}

/// Block-level Markdown AST node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownBlock {
    /// Heading of level `1..=6`.
    Heading {
        /// Heading level from 1 to 6.
        level: u8,
        /// Inline content.
        inlines: Vec<MarkdownInline>,
    },
    /// Body paragraph.
    Paragraph(Vec<MarkdownInline>),
    /// Fenced code block.
    CodeBlock {
        /// Optional normalized language identifier from the fence info string.
        language: Option<String>,
        /// Raw code content.
        code: String,
    },
    /// Nested blockquote container.
    BlockQuote(Vec<MarkdownBlock>),
    /// Ordered or unordered list.
    List {
        /// `true` for ordered (`1.`, `1)`) lists.
        ordered: bool,
        /// Starting index for ordered lists.
        start: u64,
        /// List items.
        items: Vec<MarkdownListItem>,
    },
    /// GFM pipe table.
    Table {
        /// Header cell inline content.
        headers: Vec<Vec<MarkdownInline>>,
        /// Column alignments matching `headers.len()`.
        alignments: Vec<TableAlignment>,
        /// Body rows padded/truncated to `headers.len()`.
        rows: Vec<Vec<Vec<MarkdownInline>>>,
    },
    /// Horizontal thematic divider.
    Rule,
}

/// A single item inside a Markdown list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownListItem {
    /// Optional GFM task checkbox state (`Some(false)` for `[ ]`, `Some(true)` for `[x]`).
    pub checked: Option<bool>,
    /// Block content inside this list item.
    pub blocks: Vec<MarkdownBlock>,
}

/// Inline Markdown AST node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownInline {
    /// Literal text.
    Text(String),
    /// Bold / strong emphasis.
    Bold(Vec<MarkdownInline>),
    /// Italic emphasis.
    Italic(Vec<MarkdownInline>),
    /// Strikethrough text.
    Strikethrough(Vec<MarkdownInline>),
    /// Inline monospace code span.
    Code(String),
    /// Validated clickable link.
    Link {
        /// Formatted link text.
        label: Vec<MarkdownInline>,
        /// Validated safe destination URL.
        url: SafeUrl,
    },
    /// Blocked link rendered as plain non-clickable text.
    UnsafeLink {
        /// Plain visible label text.
        label: String,
        /// Sanitized scheme label (e.g. `"javascript"`, `"data"`, `"unsafe"`).
        blocked_scheme: String,
    },
    /// Hard line break inside a paragraph.
    LineBreak,
}

/// Rendering options for [`markdown_view_doc`] and [`markdown_view_with_options`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MarkdownOptions {
    /// Shows a copy button on fenced code block headers.
    pub show_copy_code_button: bool,
    /// Displays a muted `(blocked: scheme)` label next to unsafe links.
    pub show_blocked_link_notice: bool,
    /// Uses tighter spacing between blocks for dense sidebars and inspectors.
    pub compact: bool,
    /// Allows text selection inside paragraphs and headings.
    pub selectable: bool,
}

impl Default for MarkdownOptions {
    fn default() -> Self {
        Self {
            show_copy_code_button: true,
            show_blocked_link_notice: true,
            compact: false,
            selectable: true,
        }
    }
}

/// Interaction events emitted during Markdown rendering.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MarkdownEvent {
    /// Safe URL clicked by the user this frame, if any.
    pub link_clicked: Option<SafeUrl>,
    /// Code block content copied via a copy button this frame, if any.
    pub copied_code: Option<String>,
}

impl MarkdownEvent {
    fn merge(&mut self, other: MarkdownEvent) {
        if self.link_clicked.is_none() {
            self.link_clicked = other.link_clicked;
        }
        if self.copied_code.is_none() {
            self.copied_code = other.copied_code;
        }
    }
}

/// Parses Markdown text into a structured [`MarkdownDoc`] AST without panicking on malformed
/// or deeply nested input.
pub fn parse_markdown(input: &str) -> MarkdownDoc {
    let normalized = normalize_newlines(input);
    let lines: Vec<&str> = normalized.split('\n').collect();
    MarkdownDoc {
        blocks: parse_blocks(&lines, 0),
    }
}

/// Parses and renders Markdown with default [`MarkdownOptions`].
pub fn markdown_view(ui: &mut Ui<'_>, source: &str) -> MarkdownEvent {
    markdown_view_with_options(ui, source, MarkdownOptions::default())
}

/// Parses and renders Markdown using explicit [`MarkdownOptions`].
pub fn markdown_view_with_options(
    ui: &mut Ui<'_>,
    source: &str,
    options: MarkdownOptions,
) -> MarkdownEvent {
    let doc = parse_markdown(source);
    markdown_view_doc(ui, &doc, options)
}

/// Renders a pre-parsed [`MarkdownDoc`] with native CPUI widgets and safe link handling.
pub fn markdown_view_doc(
    ui: &mut Ui<'_>,
    doc: &MarkdownDoc,
    options: MarkdownOptions,
) -> MarkdownEvent {
    let gap = if options.compact { 6.0 } else { 10.0 };
    render_blocks(ui, &doc.blocks, options, 0, gap)
}

fn normalize_newlines(input: &str) -> String {
    if !input.contains('\r') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

fn leading_spaces(line: &str) -> usize {
    let mut count = 0;
    for b in line.bytes() {
        match b {
            b' ' => count += 1,
            b'\t' => count += 4 - (count % 4),
            _ => break,
        }
    }
    count
}

fn strip_indent(line: &str, max_spaces: usize) -> &str {
    let mut remaining = max_spaces;
    let mut idx = 0;
    for (pos, ch) in line.char_indices() {
        if remaining == 0 {
            return &line[pos..];
        }
        match ch {
            ' ' => {
                remaining -= 1;
                idx = pos + 1;
            }
            '\t' => {
                let step = 4.min(remaining);
                remaining -= step;
                idx = pos + 1;
            }
            _ => return &line[pos..],
        }
    }
    &line[idx.min(line.len())..]
}

fn is_blank(line: &str) -> bool {
    line.bytes().all(|b| b == b' ' || b == b'\t')
}

fn parse_fence_open(line: &str) -> Option<(u8, usize, Option<String>)> {
    if leading_spaces(line) > 3 {
        return None;
    }
    let trimmed = line.trim_start_matches(' ');
    let bytes = trimmed.as_bytes();
    let &ch = bytes.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = bytes.iter().take_while(|&&b| b == ch).count();
    if len < 3 {
        return None;
    }
    let info = trimmed[len..].trim();
    if ch == b'`' && info.contains('`') {
        return None;
    }
    let language = info
        .split_whitespace()
        .next()
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Some((ch, len, language))
}

fn is_fence_close(line: &str, fence_char: u8, min_len: usize) -> bool {
    if leading_spaces(line) > 3 {
        return false;
    }
    let trimmed = line.trim_start_matches(' ');
    let len = trimmed.bytes().take_while(|&b| b == fence_char).count();
    len >= min_len && trimmed[len..].bytes().all(|b| b == b' ' || b == b'\t')
}

fn parse_atx_heading(line: &str) -> Option<(u8, &str)> {
    if leading_spaces(line) > 3 {
        return None;
    }
    let trimmed = line.trim_start_matches(' ');
    let level = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &trimmed[level..];
    if !rest.is_empty() && !matches!(rest.as_bytes()[0], b' ' | b'\t') {
        return None;
    }
    let content = rest.trim_matches(|c| c == ' ' || c == '\t');
    let content = strip_trailing_hashes(content);
    Some((level as u8, content))
}

fn strip_trailing_hashes(s: &str) -> &str {
    let trimmed = s.trim_end_matches('#');
    if trimmed.len() == s.len() {
        return s;
    }
    if trimmed.is_empty() || trimmed.ends_with(' ') || trimmed.ends_with('\t') {
        trimmed.trim_end_matches(|c| c == ' ' || c == '\t')
    } else {
        s
    }
}

fn is_thematic_rule(line: &str) -> bool {
    if leading_spaces(line) > 3 {
        return false;
    }
    let trimmed = line.trim_start_matches(' ');
    let mut marker: Option<u8> = None;
    let mut count = 0usize;
    for b in trimmed.bytes() {
        match b {
            b' ' | b'\t' => {}
            b'-' | b'*' | b'_' => {
                if let Some(m) = marker {
                    if m != b {
                        return false;
                    }
                } else {
                    marker = Some(b);
                }
                count += 1;
            }
            _ => return false,
        }
    }
    count >= 3
}

fn parse_setext_underline(line: &str) -> Option<u8> {
    if leading_spaces(line) > 3 {
        return None;
    }
    let trimmed = line.trim_matches(|c| c == ' ' || c == '\t');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().all(|b| b == b'=') {
        Some(1)
    } else if trimmed.bytes().all(|b| b == b'-') {
        Some(2)
    } else {
        None
    }
}

fn is_blockquote_line(line: &str) -> bool {
    leading_spaces(line) <= 3 && line.trim_start_matches(' ').starts_with('>')
}

fn strip_blockquote_prefix(line: &str) -> &str {
    let trimmed = line.trim_start_matches(' ');
    let rest = trimmed.strip_prefix('>').unwrap_or(trimmed);
    rest.strip_prefix(' ').unwrap_or(rest)
}

#[derive(Debug, Clone, Copy)]
struct ListMarker {
    ordered: bool,
    number: u64,
    content_indent: usize,
    marker_end: usize,
}

fn parse_list_marker(line: &str) -> Option<ListMarker> {
    let indent = leading_spaces(line);
    if indent > 3 {
        return None;
    }
    let trimmed = strip_indent(line, indent);
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let base_offset = line.len() - trimmed.len();
    if matches!(bytes[0], b'-' | b'*' | b'+') {
        if bytes.len() > 1 && matches!(bytes[1], b' ' | b'\t') {
            return Some(ListMarker {
                ordered: false,
                number: 1,
                content_indent: indent + 2,
                marker_end: base_offset + 2,
            });
        }
        return None;
    }

    let digit_count = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if (1..=9).contains(&digit_count)
        && bytes.len() > digit_count + 1
        && matches!(bytes[digit_count], b'.' | b')')
        && matches!(bytes[digit_count + 1], b' ' | b'\t')
    {
        let num = trimmed[..digit_count].parse::<u64>().ok()?;
        return Some(ListMarker {
            ordered: true,
            number: num,
            content_indent: indent + digit_count + 2,
            marker_end: base_offset + digit_count + 2,
        });
    }
    None
}

fn parse_task_prefix(text: &str) -> (Option<bool>, &str) {
    if let Some(rest) = text.strip_prefix("[ ] ") {
        (Some(false), rest)
    } else if let Some(rest) = text
        .strip_prefix("[x] ")
        .or_else(|| text.strip_prefix("[X] "))
    {
        (Some(true), rest)
    } else if text == "[ ]" {
        (Some(false), "")
    } else if text == "[x]" || text == "[X]" {
        (Some(true), "")
    } else {
        (None, text)
    }
}

fn split_table_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let trimmed = if has_unescaped_trailing_pipe(trimmed) {
        &trimmed[..trimmed.len() - 1]
    } else {
        trimmed
    };

    let mut cells = Vec::new();
    let mut current = String::new();
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    let mut tick_run = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'|' && tick_run == 0 {
            current.push('|');
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            let count = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            for _ in 0..count {
                current.push('`');
            }
            if tick_run == 0 {
                tick_run = count;
            } else if tick_run == count {
                tick_run = 0;
            }
            i += count;
            continue;
        }
        if bytes[i] == b'|' && tick_run == 0 {
            cells.push(current.trim().to_owned());
            current.clear();
            i += 1;
            continue;
        }
        let ch = trimmed[i..].chars().next().unwrap();
        current.push(ch);
        i += ch.len_utf8();
    }
    cells.push(current.trim().to_owned());
    cells
}

fn has_unescaped_trailing_pipe(s: &str) -> bool {
    if !s.ends_with('|') {
        return false;
    }
    let backslashes = s[..s.len() - 1]
        .bytes()
        .rev()
        .take_while(|&b| b == b'\\')
        .count();
    backslashes % 2 == 0
}

fn parse_table_delimiter(line: &str) -> Option<Vec<TableAlignment>> {
    if !line.contains('|') && !line.contains('-') {
        return None;
    }
    let raw_cells = split_table_cells(line);
    if raw_cells.is_empty() {
        return None;
    }
    let mut alignments = Vec::with_capacity(raw_cells.len());
    for cell in raw_cells {
        let s = cell.trim();
        if s.is_empty() {
            return None;
        }
        let left = s.starts_with(':');
        let right = s.ends_with(':');
    let without_left = s.strip_prefix(':').unwrap_or(s);
    let inner = without_left.strip_suffix(':').unwrap_or(without_left);
        if inner.is_empty() || !inner.bytes().all(|b| b == b'-') {
            return None;
        }
        alignments.push(match (left, right) {
            (true, true) => TableAlignment::Center,
            (false, true) => TableAlignment::Right,
            _ => TableAlignment::Left,
        });
    }
    Some(alignments)
}

fn try_parse_table(lines: &[&str], start: usize) -> Option<(MarkdownBlock, usize)> {
    if start + 1 >= lines.len() {
        return None;
    }
    let header_line = lines[start];
    if !header_line.contains('|') {
        return None;
    }
    let alignments = parse_table_delimiter(lines[start + 1])?;
    let header_cells = split_table_cells(header_line);
    if header_cells.len() != alignments.len() || header_cells.is_empty() {
        return None;
    }
    let cols = header_cells.len();
    let headers = header_cells
        .into_iter()
        .map(|cell| parse_inlines(&cell, 0))
        .collect();

    let mut rows = Vec::new();
    let mut idx = start + 2;
    while idx < lines.len() {
        let line = lines[idx];
        if is_blank(line)
            || parse_fence_open(line).is_some()
            || parse_atx_heading(line).is_some()
            || is_thematic_rule(line)
            || is_blockquote_line(line)
            || !line.contains('|')
        {
            break;
        }
        let mut cells = split_table_cells(line);
        cells.truncate(cols);
        while cells.len() < cols {
            cells.push(String::new());
        }
        rows.push(cells.into_iter().map(|c| parse_inlines(&c, 0)).collect());
        idx += 1;
    }

    Some((
        MarkdownBlock::Table {
            headers,
            alignments,
            rows,
        },
        idx,
    ))
}

fn parse_blocks(lines: &[&str], depth: usize) -> Vec<MarkdownBlock> {
    let mut blocks = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];

        if is_blank(line) {
            i += 1;
            continue;
        }

        if let Some((fence_char, fence_len, language)) = parse_fence_open(line) {
            let base_indent = leading_spaces(line);
            let mut code_lines = Vec::new();
            i += 1;
            while i < lines.len() {
                if is_fence_close(lines[i], fence_char, fence_len) {
                    i += 1;
                    break;
                }
                code_lines.push(strip_indent(lines[i], base_indent));
                i += 1;
            }
            blocks.push(MarkdownBlock::CodeBlock {
                language,
                code: code_lines.join("\n"),
            });
            continue;
        }

        if let Some((level, content)) = parse_atx_heading(line) {
            blocks.push(MarkdownBlock::Heading {
                level,
                inlines: parse_inlines(content, 0),
            });
            i += 1;
            continue;
        }

        if is_thematic_rule(line) {
            blocks.push(MarkdownBlock::Rule);
            i += 1;
            continue;
        }

        if let Some((table, next)) = try_parse_table(lines, i) {
            blocks.push(table);
            i = next;
            continue;
        }

        if is_blockquote_line(line) {
            let mut inner_lines = Vec::new();
            while i < lines.len() && is_blockquote_line(lines[i]) {
                inner_lines.push(strip_blockquote_prefix(lines[i]));
                i += 1;
            }
            let inner = if depth < MAX_MARKDOWN_NESTING {
                parse_blocks(&inner_lines, depth + 1)
            } else {
                vec![MarkdownBlock::Paragraph(parse_inlines(
                    &inner_lines.join(" "),
                    0,
                ))]
            };
            blocks.push(MarkdownBlock::BlockQuote(inner));
            continue;
        }

        if let Some(first_marker) = parse_list_marker(line) {
            let (list_block, next) = parse_list(lines, i, first_marker, depth);
            blocks.push(list_block);
            i = next;
            continue;
        }

        // Paragraph (with optional Setext underline detection on single-line heading).
        let mut para_lines = vec![line.trim_start_matches(' ')];
        i += 1;
        let mut setext_level = None;
        while i < lines.len() {
            let next = lines[i];
            if is_blank(next) {
                break;
            }
            if let Some(level) = parse_setext_underline(next) {
                setext_level = Some(level);
                i += 1;
                break;
            }
            if parse_fence_open(next).is_some()
                || parse_atx_heading(next).is_some()
                || is_thematic_rule(next)
                || is_blockquote_line(next)
                || parse_list_marker(next).is_some()
                || try_parse_table(lines, i).is_some()
            {
                break;
            }
            para_lines.push(next.trim_start_matches(' '));
            i += 1;
        }

        if let Some(level) = setext_level {
            let joined = join_soft_lines(&para_lines);
            blocks.push(MarkdownBlock::Heading {
                level,
                inlines: parse_inlines(&joined, 0),
            });
        } else {
            let inlines = parse_paragraph_lines(&para_lines);
            if !inlines.is_empty() {
                blocks.push(MarkdownBlock::Paragraph(inlines));
            }
        }
    }

    blocks
}

fn parse_list(
    lines: &[&str],
    start: usize,
    first_marker: ListMarker,
    depth: usize,
) -> (MarkdownBlock, usize) {
    let ordered = first_marker.ordered;
    let start_num = first_marker.number;
    let mut items = Vec::new();
    let mut i = start;

    while i < lines.len() {
        let Some(marker) = parse_list_marker(lines[i]) else {
            break;
        };
        if marker.ordered != ordered {
            break;
        }
        let first_text = &lines[i][marker.marker_end..];
        let (checked, first_body) = if !ordered {
            parse_task_prefix(first_text)
        } else {
            (None, first_text)
        };
        let mut item_lines = vec![first_body];
        i += 1;

        while i < lines.len() {
            let next = lines[i];
            if is_blank(next) {
                // Keep blank line only if the following non-blank line is indented into this item.
                let mut lookahead = i + 1;
                while lookahead < lines.len() && is_blank(lines[lookahead]) {
                    lookahead += 1;
                }
                if lookahead < lines.len() && leading_spaces(lines[lookahead]) >= marker.content_indent
                {
                    item_lines.push("");
                    i += 1;
                    continue;
                }
                break;
            }
            if leading_spaces(next) >= marker.content_indent {
                item_lines.push(strip_indent(next, marker.content_indent));
                i += 1;
                continue;
            }
            if parse_list_marker(next).is_some()
                || parse_fence_open(next).is_some()
                || parse_atx_heading(next).is_some()
                || is_thematic_rule(next)
                || is_blockquote_line(next)
            {
                break;
            }
            item_lines.push(next.trim_start_matches(' '));
            i += 1;
        }

        let item_blocks = if depth < MAX_MARKDOWN_NESTING {
            parse_blocks(&item_lines, depth + 1)
        } else {
            let joined = join_soft_lines(&item_lines);
            vec![MarkdownBlock::Paragraph(parse_inlines(&joined, 0))]
        };
        items.push(MarkdownListItem {
            checked,
            blocks: item_blocks,
        });
    }

    (
        MarkdownBlock::List {
            ordered,
            start: start_num,
            items,
        },
        i,
    )
}

fn join_soft_lines(lines: &[&str]) -> String {
    let mut out = String::new();
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(line.trim());
    }
    out
}

fn parse_paragraph_lines(lines: &[&str]) -> Vec<MarkdownInline> {
    let mut out = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let is_last = idx + 1 == lines.len();
        let hard_break = !is_last && (line.ends_with("  ") || line.ends_with('\\'));
        let content = if hard_break {
            line.strip_suffix('\\')
                .unwrap_or_else(|| line.trim_end_matches(' '))
        } else {
            line.trim_end_matches(' ')
        };
        let mut parsed = parse_inlines(content, 0);
        out.append(&mut parsed);
        if !is_last {
            if hard_break {
                out.push(MarkdownInline::LineBreak);
            } else {
                push_text(&mut out, " ");
            }
        }
    }
    out
}

fn push_text(out: &mut Vec<MarkdownInline>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(MarkdownInline::Text(existing)) = out.last_mut() {
        existing.push_str(text);
    } else {
        out.push(MarkdownInline::Text(text.to_owned()));
    }
}

fn push_char(out: &mut Vec<MarkdownInline>, ch: char) {
    if let Some(MarkdownInline::Text(existing)) = out.last_mut() {
        existing.push(ch);
    } else {
        let mut s = String::new();
        s.push(ch);
        out.push(MarkdownInline::Text(s));
    }
}

fn parse_inlines(input: &str, depth: usize) -> Vec<MarkdownInline> {
    if depth >= MAX_MARKDOWN_NESTING * 2 {
        return if input.is_empty() {
            Vec::new()
        } else {
            vec![MarkdownInline::Text(input.to_owned())]
        };
    }

    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() => {
                push_char(&mut out, bytes[i + 1] as char);
                i += 2;
            }
            b'`' => {
                let tick_len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                if let Some((code, next)) = find_closing_ticks(input, i + tick_len, tick_len) {
                    out.push(MarkdownInline::Code(code));
                    i = next;
                } else {
                    push_text(&mut out, &input[i..i + tick_len]);
                    i += tick_len;
                }
            }
            b'!' if i + 1 < bytes.len() && bytes[i + 1] == b'[' => {
                if let Some((alt, dest, next)) = parse_link_syntax(input, i + 1) {
                    if let Some(safe) = sanitize_url(&dest) {
                        let visible = if alt.trim().is_empty() {
                            safe.as_str().to_owned()
                        } else {
                            alt.to_owned()
                        };
                        out.push(MarkdownInline::Link {
                            label: vec![MarkdownInline::Text(visible)],
                            url: safe,
                        });
                    } else if alt.trim().is_empty() {
                        push_text(&mut out, "[image]");
                    } else {
                        push_text(&mut out, &format!("[image: {}]", alt.trim()));
                    }
                    i = next;
                } else {
                    push_char(&mut out, '!');
                    i += 1;
                }
            }
            b'[' => {
                if let Some((label_raw, dest, next)) = parse_link_syntax(input, i) {
                    if let Some(safe) = sanitize_url(&dest) {
                        let label = parse_inlines(label_raw, depth + 1);
                        out.push(MarkdownInline::Link { label, url: safe });
                    } else {
                        let plain = inlines_to_plain_text(&parse_inlines(label_raw, depth + 1));
                        out.push(MarkdownInline::UnsafeLink {
                            label: if plain.is_empty() {
                                dest.trim().to_owned()
                            } else {
                                plain
                            },
                            blocked_scheme: extract_blocked_scheme(&dest),
                        });
                    }
                    i = next;
                } else {
                    push_char(&mut out, '[');
                    i += 1;
                }
            }
            b'<' => {
                if let Some(end_rel) = input[i + 1..].find('>') {
                    let candidate = &input[i + 1..i + 1 + end_rel];
                    if let Some(safe) = sanitize_url(candidate) {
                        let display = safe.as_str().to_owned();
                        out.push(MarkdownInline::Link {
                            label: vec![MarkdownInline::Text(display)],
                            url: safe,
                        });
                        i += end_rel + 2;
                        continue;
                    }
                }
                push_char(&mut out, '<');
                i += 1;
            }
            b'~' if i + 1 < bytes.len() && bytes[i + 1] == b'~' => {
                if let Some(end) = find_closing_delim(input, i + 2, b"~~") {
                    if end > i + 2 {
                        let inner = parse_inlines(&input[i + 2..end], depth + 1);
                        out.push(MarkdownInline::Strikethrough(inner));
                        i = end + 2;
                        continue;
                    }
                }
                push_text(&mut out, "~~");
                i += 2;
            }
            b'*' | b'_' => {
                let ch = bytes[i];
                let prev_alnum = i > 0 && bytes[i - 1].is_ascii_alphanumeric();
                let run_len = bytes[i..].iter().take_while(|&&b| b == ch).count();

                // Guard `_` inside identifiers like `my_var_name`.
                if ch == b'_' && prev_alnum {
                    push_text(&mut out, &input[i..i + run_len]);
                    i += run_len;
                    continue;
                }

                if run_len >= 3 {
                    let delim = if ch == b'*' { b"***" } else { b"___" };
                    if let Some(end) = find_closing_emphasis(input, i + 3, delim, ch == b'_') {
                        if end > i + 3 {
                            let inner = parse_inlines(&input[i + 3..end], depth + 1);
                            out.push(MarkdownInline::Bold(vec![MarkdownInline::Italic(inner)]));
                            i = end + 3;
                            continue;
                        }
                    }
                }

                if run_len >= 2 {
                    let delim = if ch == b'*' { b"**" } else { b"__" };
                    if let Some(end) = find_closing_emphasis(input, i + 2, delim, ch == b'_') {
                        if end > i + 2 {
                            let inner = parse_inlines(&input[i + 2..end], depth + 1);
                            out.push(MarkdownInline::Bold(inner));
                            i = end + 2;
                            continue;
                        }
                    }
                }

                let delim = if ch == b'*' { b"*" } else { b"_" };
                if let Some(end) = find_closing_emphasis(input, i + 1, delim, ch == b'_') {
                    if end > i + 1 {
                        let inner = parse_inlines(&input[i + 1..end], depth + 1);
                        out.push(MarkdownInline::Italic(inner));
                        i = end + 1;
                        continue;
                    }
                }

                push_char(&mut out, ch as char);
                i += 1;
            }
            _ => {
                let ch = input[i..].chars().next().unwrap();
                push_char(&mut out, ch);
                i += ch.len_utf8();
            }
        }
    }

    out
}

fn find_closing_ticks(input: &str, from: usize, tick_len: usize) -> Option<(String, usize)> {
    let bytes = input.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let count = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if count == tick_len {
                let raw = &input[from..i];
                let code = if raw.len() >= 2
                    && raw.starts_with(' ')
                    && raw.ends_with(' ')
                    && raw.bytes().any(|b| b != b' ')
                {
                    &raw[1..raw.len() - 1]
                } else {
                    raw
                };
                return Some((code.to_owned(), i + count));
            }
            i += count;
        } else {
            i += 1;
        }
    }
    None
}

fn skip_escaped(bytes: &[u8], i: usize) -> usize {
    if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
        i + 2
    } else {
        i + 1
    }
}

fn find_closing_delim(input: &str, from: usize, delim: &[u8]) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut i = from;
    while i + delim.len() <= bytes.len() {
        if bytes[i] == b'\\' {
            i = skip_escaped(bytes, i);
            continue;
        }
        if bytes[i] == b'`' {
            let tick_len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some((_, next)) = find_closing_ticks(input, i + tick_len, tick_len) {
                i = next;
                continue;
            }
            i += tick_len;
            continue;
        }
        if &bytes[i..i + delim.len()] == delim {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_closing_emphasis(
    input: &str,
    from: usize,
    delim: &[u8],
    word_boundary: bool,
) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut i = from;
    while i + delim.len() <= bytes.len() {
        if bytes[i] == b'\\' {
            i = skip_escaped(bytes, i);
            continue;
        }
        if bytes[i] == b'`' {
            let tick_len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some((_, next)) = find_closing_ticks(input, i + tick_len, tick_len) {
                i = next;
                continue;
            }
            i += tick_len;
            continue;
        }
        if &bytes[i..i + delim.len()] == delim {
            let after_idx = i + delim.len();
            let prev_space = i > from && bytes[i - 1].is_ascii_whitespace();
            let next_alnum = after_idx < bytes.len() && bytes[after_idx].is_ascii_alphanumeric();
            if !prev_space && (!word_boundary || !next_alnum) {
                // Avoid splitting a `**` closer when scanning for single `*`.
                if delim.len() == 1 && after_idx < bytes.len() && bytes[after_idx] == delim[0] {
                    i += 2;
                    continue;
                }
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Parses `[label](destination "optional title")` starting at `[`.
fn parse_link_syntax(input: &str, start: usize) -> Option<(&str, String, usize)> {
    let bytes = input.as_bytes();
    if bytes.get(start) != Some(&b'[') {
        return None;
    }
    let mut i = start + 1;
    let mut bracket_depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i = skip_escaped(bytes, i),
            b'`' => {
                let tick_len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                if let Some((_, next)) = find_closing_ticks(input, i + tick_len, tick_len) {
                    i = next;
                } else {
                    i += tick_len;
                }
            }
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                bracket_depth -= 1;
                if bracket_depth == 0 {
                    break;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    if bracket_depth != 0 || bytes.get(i + 1) != Some(&b'(') {
        return None;
    }
    let label = &input[start + 1..i];
    let dest_start = i + 2;
    let mut j = dest_start;
    let mut paren_depth = 1usize;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => j = skip_escaped(bytes, j),
            b'(' => {
                paren_depth += 1;
                j += 1;
            }
            b')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    break;
                }
                j += 1;
            }
            _ => j += 1,
        }
    }
    if paren_depth != 0 {
        return None;
    }
    let inner = input[dest_start..j].trim();
    let dest = if let Some(after_lt) = inner.strip_prefix('<') {
        match after_lt.find('>') {
            Some(gt) => after_lt[..gt].to_owned(),
            None => inner.to_owned(),
        }
    } else {
        // Strip optional trailing title `"..."` or `'...'`.
        inner
            .split_once(|c: char| c.is_ascii_whitespace())
            .map_or(inner, |(url, _)| url)
            .to_owned()
    };
    Some((label, dest, j + 1))
}

fn inlines_to_plain_text(inlines: &[MarkdownInline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        match inline {
            MarkdownInline::Text(s) | MarkdownInline::Code(s) => out.push_str(s),
            MarkdownInline::Bold(children)
            | MarkdownInline::Italic(children)
            | MarkdownInline::Strikethrough(children)
            | MarkdownInline::Link {
                label: children, ..
            } => out.push_str(&inlines_to_plain_text(children)),
            MarkdownInline::UnsafeLink { label, .. } => out.push_str(label),
            MarkdownInline::LineBreak => out.push(' '),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// CPUI Renderer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default)]
struct RunStyle {
    bold: bool,
    italic: bool,
    strike: bool,
    link_index: Option<usize>,
}

fn render_blocks(
    ui: &mut Ui<'_>,
    blocks: &[MarkdownBlock],
    options: MarkdownOptions,
    list_depth: usize,
    gap: f32,
) -> MarkdownEvent {
    let mut event = MarkdownEvent::default();
    ui.column().w_fill().gap(gap).children(|ui| {
        for (idx, block) in blocks.iter().enumerate() {
            let block_event = ui.key(idx, |ui| match block {
                MarkdownBlock::Heading { level, inlines } => {
                    render_heading(ui, *level, inlines, options)
                }
                MarkdownBlock::Paragraph(inlines) => {
                    render_rich_inlines(ui, inlines, options, Align::Start, None, None)
                }
                MarkdownBlock::CodeBlock { language, code } => {
                    render_code_block(ui, language.as_deref(), code, options)
                }
                MarkdownBlock::BlockQuote(children) => {
                    render_blockquote(ui, children, options, list_depth)
                }
                MarkdownBlock::List {
                    ordered,
                    start,
                    items,
                } => render_list(ui, *ordered, *start, items, options, list_depth),
                MarkdownBlock::Table {
                    headers,
                    alignments,
                    rows,
                } => render_table(ui, headers, alignments, rows, options),
                MarkdownBlock::Rule => {
                    let t = ui.theme();
                    ui.column().w_fill().py(4).children(|ui| {
                        ui.container(Style::default().w_fill().h(1).bg(t.border));
                    });
                    MarkdownEvent::default()
                }
            });
            event.merge(block_event);
        }
    });
    event
}

fn render_heading(
    ui: &mut Ui<'_>,
    level: u8,
    inlines: &[MarkdownInline],
    options: MarkdownOptions,
) -> MarkdownEvent {
    let t = ui.theme();
    let (size, show_rule, muted) = match level {
        1 => (typography::TITLE, true, false),
        2 => (typography::SUBTITLE + 2.0, true, false),
        3 => (typography::SUBTITLE, false, false),
        4 => (typography::BODY_RELAXED, false, false),
        5 => (typography::BODY, false, false),
        _ => (typography::CAPTION, false, true),
    };
    let color = if muted {
        t.muted_foreground
    } else {
        t.foreground
    };

    ui.column()
        .w_fill()
        .pt(if level <= 2 { 6 } else { 2 })
        .gap(4)
        .font_bold()
        .children(|ui| {
            let ev = render_rich_inlines(ui, inlines, options, Align::Start, Some(size), Some(color));
            if show_rule {
                ui.container(Style::default().w_fill().h(1).bg(t.border));
            }
            ev
        })
}

fn render_rich_inlines(
    ui: &mut Ui<'_>,
    inlines: &[MarkdownInline],
    options: MarkdownOptions,
    align: Align,
    size_override: Option<f32>,
    color_override: Option<cpui::Color>,
) -> MarkdownEvent {
    if inlines.is_empty() {
        return MarkdownEvent::default();
    }
    let t = ui.theme();
    let pal = palette_of(&t);
    let mut urls: Vec<SafeUrl> = Vec::new();

    let el = ui.rich_text::<usize>(|rt| {
        for inline in inlines {
            emit_inline(
                rt,
                inline,
                RunStyle::default(),
                &mut urls,
                &pal,
                options.show_blocked_link_notice,
            );
        }
    });

    let el = el.w_fill().text_align(align);
    let el = match size_override {
        Some(size) => el.text_size(size),
        None => el,
    };
    let el = match color_override {
        Some(color) => el.text_color(color),
        None => el,
    };
    let clicked = if options.selectable {
        el.selectable().clicked_key()
    } else {
        el.clicked_key()
    };

    MarkdownEvent {
        link_clicked: clicked.and_then(|idx| urls.get(idx).cloned()),
        copied_code: None,
    }
}

fn emit_inline(
    rt: &mut RichTextUi<'_, '_, usize>,
    inline: &MarkdownInline,
    style: RunStyle,
    urls: &mut Vec<SafeUrl>,
    pal: &Palette,
    show_blocked_notice: bool,
) {
    match inline {
        MarkdownInline::Text(text) => {
            let run = match style.link_index {
                Some(idx) => rt.link(text, idx),
                None => rt.text(text),
            };
            apply_run_style(run, style);
        }
        MarkdownInline::Code(code) => {
            let run = match style.link_index {
                Some(idx) => rt.link(code, idx).mono().bg(pal.code_bg),
                None => rt.code(code).bg(pal.code_bg).text_color(pal.code_fg),
            };
            apply_run_style(run, style);
        }
        MarkdownInline::Bold(children) => {
            let next = RunStyle { bold: true, ..style };
            for child in children {
                emit_inline(rt, child, next, urls, pal, show_blocked_notice);
            }
        }
        MarkdownInline::Italic(children) => {
            let next = RunStyle {
                italic: true,
                ..style
            };
            for child in children {
                emit_inline(rt, child, next, urls, pal, show_blocked_notice);
            }
        }
        MarkdownInline::Strikethrough(children) => {
            let next = RunStyle {
                strike: true,
                ..style
            };
            for child in children {
                emit_inline(rt, child, next, urls, pal, show_blocked_notice);
            }
        }
        MarkdownInline::Link { label, url } => {
            let idx = urls.len();
            urls.push(url.clone());
            let next = RunStyle {
                link_index: Some(idx),
                ..style
            };
            for child in label {
                emit_inline(rt, child, next, urls, pal, show_blocked_notice);
            }
        }
        MarkdownInline::UnsafeLink {
            label,
            blocked_scheme,
        } => {
            let run = rt.text(label).muted();
            apply_run_style(run, RunStyle { link_index: None, ..style });
            if show_blocked_notice {
                rt.text(format_args!(" (blocked: {blocked_scheme})"))
                    .text_color(pal.warning_fg)
                    .bg(pal.warning_bg);
            }
        }
        MarkdownInline::LineBreak => {
            rt.text("\n");
        }
    }
}

fn apply_run_style(mut run: cpui::TextRun<'_>, style: RunStyle) {
    if style.bold {
        run = run.font_bold();
    }
    if style.italic {
        run = run.italic();
    }
    if style.strike {
        run = run.line_through();
    }
    let _ = run;
}

fn render_code_block(
    ui: &mut Ui<'_>,
    language: Option<&str>,
    code: &str,
    options: MarkdownOptions,
) -> MarkdownEvent {
    let t = ui.theme();
    let pal = palette_of(&t);
    let mut copied_code = None;

    let frame = Style::column()
        .w_fill()
        .bg(pal.code_bg)
        .border(1, pal.code_border)
        .rounded(radius::CONTROL);

    ui.container(frame).children(|ui| {
        if language.is_some() || options.show_copy_code_button {
            ui.row()
                .w_fill()
                .px(10)
                .py(4)
                .gap(8)
                .items_center()
                .justify_between()
                .bg(pal.table_header_bg)
                .rounded_t(radius::CONTROL - 1.0)
                .children(|ui| {
                    ui.text(language.unwrap_or("text"))
                        .text_size(11)
                        .mono()
                        .font_medium()
                        .text_color(t.muted_foreground);
                    if options.show_copy_code_button
                        && ui
                            .button("Copy")
                            .icon(IconName::Copy)
                            .ghost()
                            .small()
                            .tooltip("Copy code block")
                            .clicked()
                    {
                        ui.copy_text(code);
                        copied_code = Some(code.to_owned());
                    }
                });
            ui.container(Style::default().w_fill().h(1).bg(pal.code_border));
        }

        ui.column().w_fill().p(10).gap(2).mono().children(|ui| {
            if code.is_empty() {
                ui.text(" ").text_size(typography::CODE);
            } else {
                for (i, line) in code.split('\n').enumerate() {
                    ui.key(i, |ui| {
                        let shown = if line.is_empty() { " " } else { line };
                        ui.text(shown)
                            .text_size(typography::CODE)
                            .text_color(pal.code_fg)
                            .w_fill()
                            .when(options.selectable, |el| el.selectable());
                    });
                }
            }
        });
    });

    MarkdownEvent {
        link_clicked: None,
        copied_code,
    }
}

fn render_blockquote(
    ui: &mut Ui<'_>,
    blocks: &[MarkdownBlock],
    options: MarkdownOptions,
    list_depth: usize,
) -> MarkdownEvent {
    let t = ui.theme();
    let pal = palette_of(&t);
    ui.row()
        .w_fill()
        .gap(0)
        .items_stretch()
        .bg(pal.bg_muted.alpha(0.65))
        .rounded(radius::SM)
        .children(|ui| {
            ui.container(
                Style::default()
                    .w(3)
                    .h_fill()
                    .rounded_l(radius::SM)
                    .bg(pal.border_strong),
            );
            ui.column().w_fill().px(12).py(8).children(|ui| {
                render_blocks(ui, blocks, options, list_depth, 6.0)
            })
        })
}

fn render_list(
    ui: &mut Ui<'_>,
    ordered: bool,
    start: u64,
    items: &[MarkdownListItem],
    options: MarkdownOptions,
    list_depth: usize,
) -> MarkdownEvent {
    let t = ui.theme();
    let pal = palette_of(&t);
    let mut event = MarkdownEvent::default();

    ui.column().w_fill().gap(4).pl(6).children(|ui| {
        for (idx, item) in items.iter().enumerate() {
            let item_ev = ui.key(idx, |ui| {
                ui.row().w_fill().gap(8).items_start().children(|ui| {
                    if let Some(checked) = item.checked {
                        let box_style = if checked {
                            Style::row()
                                .size(14, 14)
                                .center()
                                .mt(2)
                                .bg(pal.accent)
                                .rounded(3)
                        } else {
                            Style::row()
                                .size(14, 14)
                                .center()
                                .mt(2)
                                .bg(pal.bg_surface)
                                .border(1, pal.border_strong)
                                .rounded(3)
                        };
                        ui.container(box_style).children(|ui| {
                            if checked {
                                ui.icon(IconName::Check)
                                    .size(10)
                                    .text_color(pal.accent_foreground);
                            }
                        });
                    } else if ordered {
                        let number = start.saturating_add(idx as u64);
                        ui.text(format_args!("{number}."))
                            .w(22)
                            .text_align(Align::End)
                            .tabular_nums(true)
                            .text_color(t.muted_foreground);
                    } else {
                        let bullet = match list_depth % 3 {
                            0 => "•",
                            1 => "◦",
                            _ => "▪",
                        };
                        ui.text(bullet)
                            .w(12)
                            .text_align(Align::Center)
                            .text_color(t.muted_foreground);
                    }

                    ui.column().w_fill().children(|ui| {
                        render_blocks(ui, &item.blocks, options, list_depth + 1, 4.0)
                    })
                })
            });
            event.merge(item_ev);
        }
    });

    event
}

fn render_table(
    ui: &mut Ui<'_>,
    headers: &[Vec<MarkdownInline>],
    alignments: &[TableAlignment],
    rows: &[Vec<Vec<MarkdownInline>>],
    options: MarkdownOptions,
) -> MarkdownEvent {
    if headers.is_empty() {
        return MarkdownEvent::default();
    }
    let t = ui.theme();
    let pal = palette_of(&t);
    let weights = compute_column_weights(headers, rows);
    let mut event = MarkdownEvent::default();

    let frame = Style::column()
        .w_fill()
        .bg(pal.bg_surface)
        .border(1, pal.border)
        .rounded(radius::CONTROL);

    ui.container(frame).children(|ui| {
        // Header row.
        let header_ev = ui
            .row()
            .w_fill()
            .px(10)
            .py(7)
            .gap(12)
            .items_center()
            .bg(pal.table_header_bg)
            .rounded_t(radius::CONTROL - 1.0)
            .font_semibold()
            .children(|ui| {
                let mut ev = MarkdownEvent::default();
                for (col, cell) in headers.iter().enumerate() {
                    let align = alignments
                        .get(col)
                        .copied()
                        .unwrap_or_default()
                        .to_cpui_align();
                    let w = weights.get(col).copied().unwrap_or(1.0);
                    let cell_ev = ui.key(col, |ui| {
                        ui.column().w(Sizing::Grow(w)).children(|ui| {
                            render_rich_inlines(
                                ui,
                                cell,
                                options,
                                align,
                                Some(typography::CAPTION),
                                Some(t.foreground),
                            )
                        })
                    });
                    ev.merge(cell_ev);
                }
                ev
            });
        event.merge(header_ev);

        for (r_idx, row) in rows.iter().enumerate() {
            ui.container(Style::default().w_fill().h(1).bg(pal.border));
            let is_last = r_idx + 1 == rows.len();
            let row_bg = if r_idx % 2 == 1 {
                pal.table_stripe_bg
            } else {
                pal.bg_surface
            };
            let row_ev = ui.key(r_idx, |ui| {
                ui.row()
                    .w_fill()
                    .px(10)
                    .py(6)
                    .gap(12)
                    .items_start()
                    .bg(row_bg)
                    .when(is_last, |c| c.rounded_b(radius::CONTROL - 1.0))
                    .hover(|s| s.bg(pal.table_row_hover_bg))
                    .children(|ui| {
                        let mut ev = MarkdownEvent::default();
                        for col in 0..headers.len() {
                            let cell = row.get(col).map(Vec::as_slice).unwrap_or(&[]);
                            let align = alignments
                                .get(col)
                                .copied()
                                .unwrap_or_default()
                                .to_cpui_align();
                            let w = weights.get(col).copied().unwrap_or(1.0);
                            let cell_ev = ui.key(col, |ui| {
                                ui.column().w(Sizing::Grow(w)).children(|ui| {
                                    render_rich_inlines(
                                        ui,
                                        cell,
                                        options,
                                        align,
                                        Some(typography::BODY),
                                        Some(t.foreground),
                                    )
                                })
                            });
                            ev.merge(cell_ev);
                        }
                        ev
                    })
            });
            event.merge(row_ev);
        }
    });

    event
}

fn compute_column_weights(
    headers: &[Vec<MarkdownInline>],
    rows: &[Vec<Vec<MarkdownInline>>],
) -> Vec<f32> {
    let cols = headers.len();
    let mut weights = vec![1.0_f32; cols];
    for col in 0..cols {
        let mut max_chars = inlines_to_plain_text(&headers[col]).chars().count();
        for row in rows {
            if let Some(cell) = row.get(col) {
                max_chars = max_chars.max(inlines_to_plain_text(cell).chars().count());
            }
        }
        weights[col] = (max_chars as f32 / 12.0).clamp(1.0, 3.5);
    }
    weights
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_url_allows_only_safe_schemes() {
        assert_eq!(
            sanitize_url("https://example.com/docs?a=1#top")
                .unwrap()
                .kind(),
            SafeUrlKind::Https
        );
        assert_eq!(
            sanitize_url("http://localhost:8080/health")
                .unwrap()
                .kind(),
            SafeUrlKind::Http
        );
        assert_eq!(
            sanitize_url("  MAILTO:team@example.com ").unwrap().kind(),
            SafeUrlKind::Mailto
        );

        for dangerous in [
            "",
            "javascript:alert(1)",
            "JAVASCRIPT:void(0)",
            "java\tscript:alert(1)",
            "vbscript:msgbox(1)",
            "data:text/html,<script>alert(1)</script>",
            "file:///etc/passwd",
            "ftp://example.com/file",
            "//evil.example/path",
            "relative/path.html",
            "https://",
            "https:///missing-host",
            "http://example.com\\evil",
            "mailto:",
            "mailto://evil",
            "https://example.com/\x00bad",
        ] {
            assert!(
                sanitize_url(dangerous).is_none(),
                "expected URL to be rejected: {dangerous:?}"
            );
        }
    }

    #[test]
    fn parses_headings_rules_code_and_paragraphs() {
        let doc = parse_markdown(
            "# Title\r\n\r\nParagraph with **bold**, *italic*, ***both***, ~~old~~, and `code`.\r\n\r\n```rust\nfn main() {}\n```\r\n\r\n---\r\n",
        );
        assert_eq!(doc.blocks.len(), 4);
        assert!(matches!(doc.blocks[0], MarkdownBlock::Heading { level: 1, .. }));
        let MarkdownBlock::Paragraph(inlines) = &doc.blocks[1] else {
            panic!("expected paragraph");
        };
        assert!(inlines.iter().any(|n| matches!(
            n,
            MarkdownInline::Bold(inner)
                if matches!(inner.as_slice(), [MarkdownInline::Italic(_)])
        )));
        assert_eq!(
            doc.blocks[2],
            MarkdownBlock::CodeBlock {
                language: Some("rust".to_owned()),
                code: "fn main() {}".to_owned(),
            }
        );
        assert_eq!(doc.blocks[3], MarkdownBlock::Rule);
    }

    #[test]
    fn blocks_unsafe_links_and_keeps_safe_links() {
        let doc = parse_markdown(
            "See [docs](https://example.com/guide) and [bad](javascript:alert(1)) plus ![pic](data:image/png;base64,abc).",
        );
        let MarkdownBlock::Paragraph(inlines) = &doc.blocks[0] else {
            panic!("expected paragraph");
        };
        assert!(inlines.iter().any(|node| matches!(
            node,
            MarkdownInline::Link { url, .. } if url.as_str() == "https://example.com/guide"
        )));
        assert!(inlines.iter().any(|node| matches!(
            node,
            MarkdownInline::UnsafeLink { label, blocked_scheme }
                if label == "bad" && blocked_scheme == "javascript"
        )));
        assert!(inlines.iter().any(|node| matches!(
            node,
            MarkdownInline::Text(text) if text.contains("[image: pic]")
        )));
    }

    #[test]
    fn parses_gfm_table_with_alignment_and_escaped_pipes() {
        let md = "\
| Tool | State | Notes |
| :--- | :---: | ---: |
| Clipboard | OK | a \\| b |
| Sync | Warn | `x | y` |
";
        let doc = parse_markdown(md);
        assert_eq!(doc.blocks.len(), 1);
        let MarkdownBlock::Table {
            headers,
            alignments,
            rows,
        } = &doc.blocks[0]
        else {
            panic!("expected table");
        };
        assert_eq!(headers.len(), 3);
        assert_eq!(
            alignments,
            &[
                TableAlignment::Left,
                TableAlignment::Center,
                TableAlignment::Right
            ]
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(inlines_to_plain_text(&rows[0][2]), "a | b");
        assert_eq!(inlines_to_plain_text(&rows[1][2]), "x | y");
    }

    #[test]
    fn parses_nested_task_lists_and_blockquotes() {
        let md = "\
> Quote line
> > Nested quote

- [x] Build crate
- [ ] Run tests
  - nested bullet
";
        let doc = parse_markdown(md);
        assert!(matches!(doc.blocks[0], MarkdownBlock::BlockQuote(_)));
        let MarkdownBlock::List {
            ordered, items, ..
        } = &doc.blocks[1]
        else {
            panic!("expected list");
        };
        assert!(!ordered);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].checked, Some(true));
        assert_eq!(items[1].checked, Some(false));
        assert_eq!(items[1].blocks.len(), 2);
        assert!(matches!(items[1].blocks[1], MarkdownBlock::List { .. }));
    }

    #[test]
    fn underscores_inside_identifiers_are_not_italicized() {
        let doc = parse_markdown("Keep my_snake_case_name literal, but _emphasize_ words.");
        let MarkdownBlock::Paragraph(inlines) = &doc.blocks[0] else {
            panic!("expected paragraph");
        };
        assert!(inlines.iter().any(|n| matches!(
            n,
            MarkdownInline::Text(s) if s.contains("my_snake_case_name")
        )));
        assert!(inlines.iter().any(|n| matches!(n, MarkdownInline::Italic(_))));
    }

    #[test]
    fn deeply_nested_input_is_bounded_without_panic() {
        let mut md = String::new();
        for _ in 0..40 {
            md.push_str("> ");
        }
        md.push_str("deep text");
        let doc = parse_markdown(&md);
        assert!(!doc.blocks.is_empty());

        let nested_em = format!("{}text{}", "*".repeat(60), "*".repeat(60));
        let doc = parse_markdown(&nested_em);
        assert!(!doc.blocks.is_empty());
    }

    #[test]
    fn handles_empty_autolinks_multibyte_escapes_and_double_ticks() {
        assert!(parse_markdown("").blocks.is_empty());
        assert!(parse_markdown("   \n\t\n").blocks.is_empty());

        let doc = parse_markdown(
            "Visit <https://example.com> not <javascript:alert(1)> and `` `code` `` plus [\\中文](https://example.com/zh).",
        );
        let MarkdownBlock::Paragraph(inlines) = &doc.blocks[0] else {
            panic!("expected paragraph");
        };
        assert!(inlines.iter().any(|n| matches!(
            n,
            MarkdownInline::Link { url, .. } if url.as_str() == "https://example.com"
        )));
        assert!(!inlines.iter().any(|n| matches!(
            n,
            MarkdownInline::Link { url, .. } if url.as_str().contains("javascript")
        )));
        assert!(inlines.iter().any(|n| matches!(
            n,
            MarkdownInline::Code(code) if code == "`code`"
        )));
        assert!(inlines.iter().any(|n| matches!(
            n,
            MarkdownInline::Link { url, .. } if url.as_str() == "https://example.com/zh"
        )));
    }
}
