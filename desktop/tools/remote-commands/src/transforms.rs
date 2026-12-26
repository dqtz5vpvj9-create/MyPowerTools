const AOSP_HOST_DIR: &str = "/home/lixr/aosp_host_working_dir/";
const AOSP_HOST_URL: &str = "http://r743.ipads-lab.se.sjtu.edu.cn:7112/";
const POSTCONDITIONS_DB_RSYNC: &str =
    "rsync -avP r743-autodroid:/home/lxr2/repo/androidtools/AutoDroid/data/postconditions_db/ $AutoDroid/data/postconditions_db/";

const LATEX_BLOCK_COMMANDS: &[&str] = &[
    "part",
    "chapter",
    "section",
    "subsection",
    "subsubsection",
    "paragraph",
    "subparagraph",
    "label",
    "begin",
    "end",
    "item",
];

const LATEX_STANDALONE_BLOCK_COMMANDS: &[&str] = &["emph", "textbf", "textit"];

const PROTECTED_PLAIN_TEXT_TOKENS: &[&str] = &[
    "e.g.", "i.e.", "etc.", "cf.", "vs.", "Fig.", "Eq.", "Sec.", "Tab.", "Dr.", "Mr.", "Ms.",
    "Prof.", "et al.",
];

pub fn is_known_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "replace_host_directory"
            | "remove_cpp_comments"
            | "remove_latex_comment_lines"
            | "format_latex_comma_period_lines"
            | "add_extract_result_prefix"
            | "gen_rsync_from_folders"
    )
}

pub fn apply(tool_name: &str, input: &str) -> Result<String, String> {
    match tool_name {
        "replace_host_directory" => Ok(replace_host_directory(input)),
        "remove_cpp_comments" => Ok(remove_cpp_comments(input)),
        "remove_latex_comment_lines" => Ok(remove_latex_comment_lines(input)),
        "format_latex_comma_period_lines" => Ok(format_latex_comma_period_lines(input)),
        "add_extract_result_prefix" => Ok(add_extract_result_prefix(input)),
        "gen_rsync_from_folders" => Ok(generate_rsync_commands(input)),
        _ => Err(format!(
            "Python command tool '{tool_name}' has no Rust runtime mapping."
        )),
    }
}

pub fn replace_host_directory(text: &str) -> String {
    text.replace(AOSP_HOST_DIR, AOSP_HOST_URL)
}

pub fn remove_latex_comment_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in split_lines_keep_endings(text) {
        if !line.trim_start().starts_with('%') {
            out.push_str(&line);
        }
    }
    out
}

pub fn remove_cpp_comments(source: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        StringLit,
        LineComment,
        BlockComment,
    }

    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut state = State::Normal;
    let mut quote = '\0';
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        let next = chars.get(i + 1).copied().unwrap_or('\0');

        match state {
            State::Normal => {
                if ch == '"' || ch == '\'' {
                    out.push(ch);
                    quote = ch;
                    state = State::StringLit;
                    i += 1;
                } else if ch == '/' && next == '/' {
                    state = State::LineComment;
                    i += 2;
                } else if ch == '/' && next == '*' {
                    state = State::BlockComment;
                    i += 2;
                } else {
                    out.push(ch);
                    i += 1;
                }
            }
            State::StringLit => {
                out.push(ch);
                if ch == '\\' && i + 1 < chars.len() {
                    out.push(chars[i + 1]);
                    i += 2;
                } else if ch == quote {
                    state = State::Normal;
                    i += 1;
                } else {
                    i += 1;
                }
            }
            State::LineComment => {
                if ch == '\r' && next == '\n' {
                    out.push_str("\r\n");
                    state = State::Normal;
                    i += 2;
                } else if ch == '\r' || ch == '\n' {
                    out.push(ch);
                    state = State::Normal;
                    i += 1;
                } else {
                    i += 1;
                }
            }
            State::BlockComment => {
                if ch == '*' && next == '/' {
                    state = State::Normal;
                    i += 2;
                } else if ch == '\r' && next == '\n' {
                    out.push_str("\r\n");
                    i += 2;
                } else if ch == '\r' || ch == '\n' {
                    out.push(ch);
                    i += 1;
                } else {
                    i += 1;
                }
            }
        }
    }

    out
}

pub fn add_extract_result_prefix(lines: &str) -> String {
    lines
        .replace("\r\n", "\n")
        .split('\n')
        .map(|line| format!("extract_result {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn generate_rsync_commands(lines: &str) -> String {
    let rsync = lines
        .replace("\r\n", "\n")
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| format!("rsync -avP r743-autodroid:{line} $aosp_host_working_dir/"))
        .collect::<Vec<_>>()
        .join("\n");
    format!("{rsync}\n{POSTCONDITIONS_DB_RSYNC}")
}

pub fn format_latex_comma_period_lines(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    let mut i = 0;

    let append_space_if_needed = |out: &mut String, pending: &mut bool| {
        if *pending && !out.is_empty() && !out.ends_with(' ') && !out.ends_with('\n') {
            out.push(' ');
        }
        *pending = false;
    };

    let append_newline = |out: &mut String| {
        while out.ends_with(' ') {
            out.pop();
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
    };

    while i < chars.len() {
        let ch = chars[i];

        if ch.is_whitespace() {
            pending_space = true;
            i += 1;
            continue;
        }

        if ch == '%' {
            let end = consume_latex_comment(&chars, i);
            append_space_if_needed(&mut out, &mut pending_space);
            let comment: String = chars[i..end].iter().collect();
            out.push_str(comment.trim_end());
            append_newline(&mut out);
            i = end;
            continue;
        }

        if starts_at(&chars, i, "\\[") {
            let end = consume_latex_command_math(&chars, i, "\\]");
            append_newline(&mut out);
            let segment: String = chars[i..end].iter().collect();
            out.push_str(&trim_output_lines(&segment));
            append_newline(&mut out);
            i = end;
            continue;
        }

        if starts_at(&chars, i, "\\(") {
            let end = consume_latex_command_math(&chars, i, "\\)");
            append_space_if_needed(&mut out, &mut pending_space);
            for &c in &chars[i..end] {
                out.push(c);
            }
            i = end;
            continue;
        }

        if ch == '\\' {
            let (end, name) = consume_latex_command(&chars, i);
            let token: String = chars[i..end].iter().collect();
            let is_block = LATEX_BLOCK_COMMANDS.contains(&name.as_str())
                || (LATEX_STANDALONE_BLOCK_COMMANDS.contains(&name.as_str())
                    && is_latex_command_alone_on_line(&chars, i, end));
            if is_block {
                append_newline(&mut out);
                out.push_str(&trim_output_lines(&token));
                append_newline(&mut out);
            } else {
                append_space_if_needed(&mut out, &mut pending_space);
                out.push_str(&token);
            }
            i = end;
            continue;
        }

        if ch == '$' {
            let end = consume_latex_math(&chars, i);
            if starts_at(&chars, i, "$$") {
                append_newline(&mut out);
                let segment: String = chars[i..end].iter().collect();
                out.push_str(&trim_output_lines(&segment));
                append_newline(&mut out);
            } else {
                append_space_if_needed(&mut out, &mut pending_space);
                for &c in &chars[i..end] {
                    out.push(c);
                }
            }
            i = end;
            continue;
        }

        if let Some((token, consumed)) = match_protected_plain_text_token(&chars, i) {
            append_space_if_needed(&mut out, &mut pending_space);
            out.push_str(&token);
            i += consumed;
            continue;
        }

        if ch != ',' && ch != '.' {
            append_space_if_needed(&mut out, &mut pending_space);
        }

        out.push(ch);
        if ch == ',' || ch == '.' {
            append_newline(&mut out);
            pending_space = false;
        }

        i += 1;
    }

    let trimmed = trim_output_lines(&out);
    if text.ends_with('\n') {
        format!("{trimmed}\n")
    } else {
        trimmed
    }
}

fn consume_latex_group(chars: &[char], start: usize) -> usize {
    let closer = |ch: char| match ch {
        '{' => Some('}'),
        '[' => Some(']'),
        _ => None,
    };

    let Some(first_close) = closer(chars[start]) else {
        return start + 1;
    };
    let mut stack = vec![first_close];
    let mut i = start + 1;

    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' {
            i += 2;
        } else if let Some(next_close) = closer(ch) {
            stack.push(next_close);
            i += 1;
        } else if stack.last().copied() == Some(ch) {
            stack.pop();
            i += 1;
            if stack.is_empty() {
                return i;
            }
        } else {
            i += 1;
        }
    }

    chars.len()
}

fn consume_latex_command(chars: &[char], start: usize) -> (usize, String) {
    let mut i = start + 1;
    let mut command_name = String::new();

    if i < chars.len() && chars[i].is_alphabetic() {
        let name_start = i;
        while i < chars.len() && chars[i].is_alphabetic() {
            i += 1;
        }
        command_name = chars[name_start..i].iter().collect();
        if i < chars.len() && chars[i] == '*' {
            i += 1;
        }
    } else if i < chars.len() {
        command_name.push(chars[i]);
        i += 1;
    }

    while i < chars.len() {
        let ws_start = i;
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i < chars.len() && (chars[i] == '{' || chars[i] == '[') {
            i = consume_latex_group(chars, i);
        } else {
            i = ws_start;
            break;
        }
    }

    (i, command_name)
}

fn consume_latex_math(chars: &[char], start: usize) -> usize {
    let delimiter = if starts_at(chars, start, "$$") {
        "$$"
    } else {
        "$"
    };
    let mut i = start + delimiter.len();

    while i < chars.len() {
        if chars[i] == '\\' {
            i += 2;
        } else if starts_at(chars, i, delimiter) {
            return i + delimiter.len();
        } else {
            i += 1;
        }
    }

    chars.len()
}

fn consume_latex_command_math(chars: &[char], start: usize, closer: &str) -> usize {
    let mut i = start + 2;
    while i < chars.len() {
        if starts_at(chars, i, closer) {
            return i + closer.len();
        }
        if chars[i] == '\\' {
            i += 2;
        } else {
            i += 1;
        }
    }
    chars.len()
}

fn consume_latex_comment(chars: &[char], start: usize) -> usize {
    let mut i = start;
    while i < chars.len() && chars[i] != '\r' && chars[i] != '\n' {
        i += 1;
    }
    i
}

fn is_latex_command_alone_on_line(chars: &[char], start: usize, end: usize) -> bool {
    let mut line_start = start;
    while line_start > 0 && chars[line_start - 1] != '\n' {
        line_start -= 1;
    }
    let mut line_end = end;
    while line_end < chars.len() && chars[line_end] != '\n' && chars[line_end] != '\r' {
        line_end += 1;
    }
    chars[line_start..start].iter().all(|c| c.is_whitespace())
        && chars[end..line_end].iter().all(|c| c.is_whitespace())
}

fn trim_output_lines(text: &str) -> String {
    text.replace("\r\n", "\n")
        .split('\n')
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

fn starts_at(chars: &[char], index: usize, value: &str) -> bool {
    let mut i = index;
    for expected in value.chars() {
        if chars.get(i).copied() != Some(expected) {
            return false;
        }
        i += 1;
    }
    true
}

fn split_lines_keep_endings(text: &str) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n");
    let mut lines = Vec::new();
    let mut start = 0;
    for (i, ch) in normalized.char_indices() {
        if ch == '\n' {
            lines.push(normalized[start..=i].to_owned());
            start = i + 1;
        }
    }
    if start < normalized.len() {
        lines.push(normalized[start..].to_owned());
    }
    lines
}

fn match_protected_plain_text_token(chars: &[char], start: usize) -> Option<(String, usize)> {
    if start > 0 {
        let before = chars[start - 1];
        if before.is_alphanumeric() || before == '_' || before == '~' {
            return None;
        }
    }

    for token in PROTECTED_PLAIN_TEXT_TOKENS {
        let token_chars: Vec<char> = token.chars().collect();
        let mut out = String::new();
        let mut i = start;
        let mut matched = true;

        for (index, &token_ch) in token_chars.iter().enumerate() {
            if token_ch.is_whitespace() {
                if i >= chars.len() || !chars[i].is_whitespace() {
                    matched = false;
                    break;
                }
                while i < chars.len() && chars[i].is_whitespace() {
                    i += 1;
                }
                out.push(' ');
                continue;
            }

            if i >= chars.len()
                || !chars[i].to_lowercase().eq(token_ch.to_lowercase())
            {
                matched = false;
                break;
            }

            out.push(chars[i]);
            i += 1;

            if index + 1 < token_chars.len()
                && !token_chars[index + 1].is_whitespace()
                && token_ch == '.'
            {
                while i < chars.len() && chars[i].is_whitespace() {
                    i += 1;
                }
            }
        }

        if !matched {
            continue;
        }

        let mut end = i;
        if end < chars.len() && chars[end] == ',' {
            out.push(chars[end]);
            end += 1;
        }

        if end < chars.len() {
            let after = chars[end];
            if after.is_alphanumeric() || after == '_' || after == '~' {
                continue;
            }
        }

        return Some((out, end - start));
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpp_comment_transform_preserves_strings_and_line_endings() {
        let source = "int a = 1; // trailing\n/* block */\nchar* s = \"http://x // y\";\r\n";
        assert_eq!(
            remove_cpp_comments(source),
            "int a = 1; \n\nchar* s = \"http://x // y\";\r\n"
        );
    }

    #[test]
    fn latex_comment_transform_drops_full_line_comments_only() {
        assert_eq!(
            remove_latex_comment_lines("alpha\n% comment\nbeta%\n% tail\n"),
            "alpha\nbeta%\n"
        );
    }

    #[test]
    fn latex_reflow_breaks_after_commas_and_periods_not_inside_commands() {
        let result = format_latex_comma_period_lines("\\section{A, B.} plain text, more text.");
        assert!(result.contains("\\section{A, B.}"));
        assert!(result.contains("plain text,\nmore text."));
    }

    #[test]
    fn latex_reflow_keeps_abbreviations_and_math() {
        let result = format_latex_comma_period_lines("e.g., $a, b.$ next.");
        assert!(result.contains("e.g., $a, b.$"));
        assert!(result.ends_with("next."));
    }

    #[test]
    fn extract_prefix_and_rsync_transforms_match_legacy() {
        assert_eq!(
            add_extract_result_prefix("alpha\nbeta"),
            "extract_result alpha\nextract_result beta"
        );
        let rsync = generate_rsync_commands(" /a/b \n/c ");
        assert!(rsync.starts_with("rsync -avP r743-autodroid:/a/b $aosp_host_working_dir/"));
        assert!(rsync.contains("postconditions_db"));
    }

    #[test]
    fn host_directory_transform_rewrites_legacy_path() {
        assert_eq!(
            replace_host_directory("open /home/lixr/aosp_host_working_dir/out"),
            "open http://r743.ipads-lab.se.sjtu.edu.cn:7112/out"
        );
    }
}
