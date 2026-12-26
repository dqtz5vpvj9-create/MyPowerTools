use std::collections::HashMap;

use crate::model::{RemoteCommandDefinition, is_valid_host};

pub const DEFAULT_COMMANDS_YAML: &str = r#"commands:
  - id: decode_stack
    label: "Decode Kernel Stack"
    command: "/home/lixr/.local/bin/decode_kernel_stack"
    description: "Decodes the kernel stack for debugging purposes."
    type: "shell"
    input1_label: "Kernel stack"
    input1_placeholder: "Paste the kernel stack to decode."

  - id: decode_stack_with_symbols
    label: "Decode Kernel Stack with Symbols"
    command: "/home/lixr/.local/bin/decode_kernel_stack -s"
    description: "Decodes the kernel stack with symbol resolution."
    type: "shell"
    input1_label: "Kernel stack"
    input1_placeholder: "Paste the kernel stack to decode."

  - id: gc_trace_analyzer
    label: "GC Trace Analyzer"
    command: "/home/lixr/miniconda3/envs/android_automatic/bin/python3 /home/lixr/repo/androidtools/stat_tools/gc_trace_analyzer.py"
    description: "Analyzes garbage collection traces to optimize performance."
    type: "shell"
    input1_label: "GC trace"
    input1_placeholder: "Paste the GC trace to analyze."

  - id: collect_rets
    label: "Collect Multi-app Rets"
    command: "/home/lixr/miniconda3/envs/android_automatic/bin/python3 /home/lixr/repo/androidtools/collect_MULTIAPP_rets.py"
    description: "Collects and reports on multi-application interactions."
    type: "shell"
    input1_label: "Collection input"
    input1_placeholder: "Paste the primary collection input."

  - id: collect_pc_mark_rets
    label: "Collect PCMark Rets"
    command: "/home/lixr/miniconda3/envs/android_automatic/bin/python3 /home/lixr/repo/androidtools/collect_pc_mark_rets.py"
    description: "Collects and reports on PCMark results."
    type: "shell"
    input1_label: "PCMark input"
    input1_placeholder: "Paste the PCMark collection input."

  - id: replace_host
    label: "Replace Host Directory"
    command: "replace_host_directory"
    description: "Replaces local directory paths with remote URLs."
    type: "py"
    input1_label: "Paths or text"
    input1_placeholder: "Paste text containing host working-directory paths."

  - id: remove_comments
    label: "Remove C++ Comments"
    command: "remove_cpp_comments"
    description: "Strips C++ comments from the source code."
    type: "py"
    input1_label: "C++ source"
    input1_placeholder: "Paste C or C++ source code."

  - id: remove_latex_comment_lines
    label: "Remove LaTeX Comment Lines"
    command: "remove_latex_comment_lines"
    description: "Removes LaTeX lines whose first non-whitespace character is %."
    type: "py"
    input1_label: "LaTeX source"
    input1_placeholder: "Paste LaTeX source text."

  - id: format_latex_comma_period_lines
    label: "Format LaTeX Comma/Period Lines"
    command: "format_latex_comma_period_lines"
    description: "Reflows LaTeX so plain text only breaks after commas and periods, while preserving LaTeX command syntax."
    type: "py"
    input1_label: "LaTeX source"
    input1_placeholder: "Paste LaTeX source text to reflow."

  - id: add_extract_result_prefix
    label: "Add Extract Result Prefix"
    command: "add_extract_result_prefix"
    description: "Prefixes each input line with extract_result."
    type: "py"
    input1_label: "Lines"
    input1_placeholder: "Paste one item per line."

  - id: gen_rsync_from_folders
    label: "Generate Rsync Commands from Folders"
    command: "gen_rsync_from_folders"
    description: "Given remote folder paths, generates rsync commands to sync them locally, plus postconditions_db."
    type: "py"
    input1_label: "Remote folder paths"
    input1_placeholder: "Paste one remote folder path per line."

types:
  - shell
  - py
"#;

pub fn parse_commands(text: &str) -> Vec<RemoteCommandDefinition> {
    let mut commands: Vec<HashMap<String, String>> = Vec::new();
    let mut current: Option<HashMap<String, String>> = None;
    let mut in_commands = false;

    for raw in text.replace("\r\n", "\n").split('\n') {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let starts_with_ws = raw.chars().next().is_some_and(char::is_whitespace);
        if !starts_with_ws {
            if let Some(section) = trimmed.strip_suffix(':') {
                if let Some(item) = current.take() {
                    commands.push(item);
                }
                in_commands = section == "commands";
                continue;
            }
        }

        if !in_commands {
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("- ") {
            if let Some(item) = current.take() {
                commands.push(item);
            }
            let mut map = HashMap::new();
            parse_key_value(rest, &mut map);
            current = Some(map);
            continue;
        }

        if let Some(item) = current.as_mut() {
            parse_key_value(trimmed, item);
        }
    }

    if let Some(item) = current {
        commands.push(item);
    }

    commands
        .into_iter()
        .map(create_definition)
        .filter(|cmd| !cmd.id.trim().is_empty() && !cmd.command.trim().is_empty())
        .collect()
}

pub fn try_validate(text: &str) -> Result<Vec<RemoteCommandDefinition>, String> {
    let mut has_commands_section = false;
    for raw in text.replace("\r\n", "\n").split('\n') {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let starts_with_ws = raw.chars().next().is_some_and(char::is_whitespace);
        if !starts_with_ws && trimmed.strip_suffix(':') == Some("commands") {
            has_commands_section = true;
            break;
        }
    }

    if !has_commands_section {
        return Err("YAML must have a top-level 'commands' key.".to_owned());
    }

    let commands = parse_commands(text);
    if commands.is_empty() {
        return Err("The commands list must contain at least one entry with id and command.".to_owned());
    }

    let mut seen_ids: Vec<String> = Vec::with_capacity(commands.len());
    for cmd in &commands {
        let lower_id = cmd.id.to_ascii_lowercase();
        if seen_ids.contains(&lower_id) {
            return Err(format!("Command id '{}' is duplicated.", cmd.id));
        }
        seen_ids.push(lower_id);
    }

    for cmd in &commands {
        if !cmd.command_type.eq_ignore_ascii_case("shell")
            && !cmd.command_type.eq_ignore_ascii_case("py")
        {
            return Err(format!(
                "Command '{}' has unsupported type '{}'. Use shell or py.",
                cmd.id, cmd.command_type
            ));
        }
        if !cmd.host.trim().is_empty() && !is_valid_host(&cmd.host) {
            return Err(format!(
                "Command '{}' has an invalid SSH host '{}'.",
                cmd.id, cmd.host
            ));
        }
    }

    Ok(commands)
}

fn create_definition(item: HashMap<String, String>) -> RemoteCommandDefinition {
    let id = item.get("id").cloned().unwrap_or_default();
    let command_type = item
        .get("type")
        .cloned()
        .unwrap_or_else(|| "shell".to_owned());
    let is_transform = command_type.eq_ignore_ascii_case("py");
    let label = item
        .get("label")
        .cloned()
        .unwrap_or_else(|| id.clone());
    let show_second_input = item
        .get("show_second_input")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));

    RemoteCommandDefinition {
        id,
        label,
        command: item.get("command").cloned().unwrap_or_default(),
        description: item.get("description").cloned().unwrap_or_default(),
        command_type,
        host: item.get("host").cloned().unwrap_or_default(),
        input1_label: item.get("input1_label").cloned().unwrap_or_else(|| {
            if is_transform {
                "Text input".to_owned()
            } else {
                "Primary input".to_owned()
            }
        }),
        input1_placeholder: item
            .get("input1_placeholder")
            .cloned()
            .unwrap_or_else(|| "Paste or type the command input.".to_owned()),
        input2_label: item
            .get("input2_label")
            .cloned()
            .unwrap_or_else(|| "Additional input".to_owned()),
        input2_placeholder: item
            .get("input2_placeholder")
            .cloned()
            .unwrap_or_else(|| "Optional second input.".to_owned()),
        show_second_input,
    }
}

fn parse_key_value(text: &str, target: &mut HashMap<String, String>) {
    let Some(index) = text.find(':') else {
        return;
    };
    if index == 0 {
        return;
    }

    let key = text[..index].trim().to_ascii_lowercase();
    let mut value = text[index + 1..].trim();
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        value = &value[1..value.len() - 1];
    }

    target.insert(key, value.to_owned());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_powertool_catalog() {
        let commands = parse_commands(DEFAULT_COMMANDS_YAML);
        assert_eq!(commands.len(), 11);
        assert!(commands.iter().any(|c| {
            c.id == "decode_stack"
                && c.label == "Decode Kernel Stack"
                && c.command_type == "shell"
        }));
        assert!(commands.iter().any(|c| {
            c.id == "replace_host"
                && c.command == "replace_host_directory"
                && c.command_type == "py"
        }));
        assert!(commands.iter().any(|c| {
            c.id == "gen_rsync_from_folders" && c.command_type == "py"
        }));
    }

    #[test]
    fn validates_required_section_duplicates_types_and_hosts() {
        assert!(try_validate(DEFAULT_COMMANDS_YAML).is_ok());
        assert!(try_validate("labels:\n  - a\n").is_err());
        assert!(
            try_validate("commands:\n  - id: a\n    command: echo\n  - id: A\n    command: ls\n")
                .is_err()
        );
        assert!(
            try_validate("commands:\n  - id: a\n    command: echo\n    type: invalid\n").is_err()
        );
        assert!(
            try_validate("commands:\n  - id: a\n    command: echo\n    host: -oBad=1\n").is_err()
        );
        let ok = try_validate(
            "commands:\n  - id: a\n    label: Test\n    command: /bin/true\n    type: shell\n    host: lab-01\n    show_second_input: true\n",
        )
        .unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].host, "lab-01");
        assert!(ok[0].show_second_input);
    }
}
