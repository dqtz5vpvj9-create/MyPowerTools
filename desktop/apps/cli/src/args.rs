//! Argument parsing helpers preserving legacy `MyPowerTools.Cli` flag semantics.

/// Default boolean flags recognized when extracting positional arguments from
/// legacy subcommands (mirrors `Program.cs` `GetPositionalArgs`).
pub const KNOWN_BOOLEAN_FLAGS: &[&str] = &[
    "--strict",
    "--dry-run",
    "--json",
    "--once",
    "--force",
    "--quiet",
    "--verbose",
    "--all",
    "--include-disabled",
    "--help",
    "-h",
    "--yes",
    "-y",
    "--allow-unsigned",
    "--stream",
    "--no-stream",
    "--allow-stdio-exec",
    "--stdin",
    "--include-dynamic",
];

/// Returns the value following `name` (case-insensitive) or the right-hand side of `name=value`.
pub fn get_option<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let prefix = format!("{name}=");
    let mut i = 0;
    while i < args.len() {
        let current = &args[i];
        if current.eq_ignore_ascii_case(name) {
            return args.get(i + 1).map(String::as_str);
        }
        if current.len() > prefix.len()
            && current.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
        {
            return Some(&current[prefix.len()..]);
        }
        i += 1;
    }
    None
}

/// Returns true if `name` appears as a flag (case-insensitive).
pub fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg.eq_ignore_ascii_case(name))
}

/// Extracts positional arguments while skipping known boolean flags and `--option value` pairs.
pub fn positional_args<'a>(args: &'a [String]) -> Vec<&'a str> {
    positional_args_with_flags(args, KNOWN_BOOLEAN_FLAGS)
}

/// Extracts positional arguments using an explicit set of boolean flags.
pub fn positional_args_with_flags<'a>(args: &'a [String], boolean_flags: &[&str]) -> Vec<&'a str> {
    let mut values = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let current = args[i].as_str();
        if current == "--" {
            for rest in &args[i + 1..] {
                values.push(rest.as_str());
            }
            break;
        }
        if !current.starts_with("--") {
            values.push(current);
            i += 1;
            continue;
        }
        if current.contains('=')
            || boolean_flags
                .iter()
                .any(|flag| flag.eq_ignore_ascii_case(current))
        {
            i += 1;
            continue;
        }
        if let Some(next) = args.get(i + 1) {
            if !next.starts_with("--") {
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    values
}

/// Returns true when the command asks for help (`--help` or `-h`).
pub fn wants_help(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg == "--help" || arg == "-h" || arg.eq_ignore_ascii_case("help"))
}

/// Checks for the `--help` / `-h` flags only (ignoring a positional `help`).
pub fn has_help_flag(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--help" || arg == "-h")
}

/// Writes a line to a `Write` sink, tolerating broken pipes (e.g. Shell exit during OTA apply).
pub fn write_line_tolerant<W: std::io::Write + ?Sized>(writer: &mut W, line: &str) {
    let _ = writeln!(writer, "{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_options_case_insensitively_and_inline() {
        let args = vec_s(&[
            "enable",
            "demo",
            "--DATA-ROOT",
            "/tmp/data",
            "--endpoint-address=pipe.test",
            "--include-disabled",
        ]);
        assert_eq!(get_option(&args, "--data-root"), Some("/tmp/data"));
        assert_eq!(get_option(&args, "--endpoint-address"), Some("pipe.test"));
        assert_eq!(get_option(&args, "--missing"), None);
        assert!(has_flag(&args, "--INCLUDE-DISABLED"));
        assert!(!has_flag(&args, "--json"));
        assert_eq!(positional_args(&args), vec!["enable", "demo"]);
    }

    #[test]
    fn positional_args_handles_double_dash_separator() {
        let args = vec_s(&["--json", "--", "--literal-arg", "second"]);
        assert_eq!(positional_args(&args), vec!["--literal-arg", "second"]);
    }
}
