//! NSSM 2.24-101 setting descriptors (all 49 parameters), priority mapping,
//! hook event/action matrix, and CPU affinity notation parser/formatter.

use crate::models::{NssmSettingKind, PRIORITY_CLASSES, PRIORITY_CONSTANTS};

pub const PARAMETERS_KEY: &str = "Parameters";
pub const EXIT_KEY: &str = "AppExit";
pub const HOOKS_KEY: &str = "AppEvents";
pub const SERVICES_ROOT: &str = r"SYSTEM\CurrentControlSet\Services";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NssmDefaultValue {
    Str(&'static str),
    Dword(u32),
    EmptyMultiString,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NssmSettingDescriptor {
    pub name: &'static str,
    pub kind: NssmSettingKind,
    pub default_value: NssmDefaultValue,
    pub native: bool,
    pub requires_subparameter: bool,
}

const fn reg_str(name: &'static str, kind: NssmSettingKind, default: &'static str) -> NssmSettingDescriptor {
    NssmSettingDescriptor {
        name,
        kind,
        default_value: NssmDefaultValue::Str(default),
        native: false,
        requires_subparameter: false,
    }
}

const fn reg_str_sub(
    name: &'static str,
    kind: NssmSettingKind,
    default: &'static str,
) -> NssmSettingDescriptor {
    NssmSettingDescriptor {
        name,
        kind,
        default_value: NssmDefaultValue::Str(default),
        native: false,
        requires_subparameter: true,
    }
}

const fn reg_dword(name: &'static str, default: u32) -> NssmSettingDescriptor {
    NssmSettingDescriptor {
        name,
        kind: NssmSettingKind::Dword,
        default_value: NssmDefaultValue::Dword(default),
        native: false,
        requires_subparameter: false,
    }
}

const fn reg_multi(name: &'static str) -> NssmSettingDescriptor {
    NssmSettingDescriptor {
        name,
        kind: NssmSettingKind::MultiString,
        default_value: NssmDefaultValue::EmptyMultiString,
        native: false,
        requires_subparameter: false,
    }
}

const fn native_str(name: &'static str, default: &'static str) -> NssmSettingDescriptor {
    NssmSettingDescriptor {
        name,
        kind: NssmSettingKind::Native,
        default_value: NssmDefaultValue::Str(default),
        native: true,
        requires_subparameter: false,
    }
}

const fn native_multi(name: &'static str) -> NssmSettingDescriptor {
    NssmSettingDescriptor {
        name,
        kind: NssmSettingKind::Native,
        default_value: NssmDefaultValue::EmptyMultiString,
        native: true,
        requires_subparameter: false,
    }
}

/// Complete table of 49 NSSM settings matching `NssmManager.Contracts/NssmSettings.cs`.
pub const ALL_SETTINGS: &[NssmSettingDescriptor] = &[
    reg_str("Application", NssmSettingKind::ExpandString, ""),
    reg_str("AppParameters", NssmSettingKind::ExpandString, ""),
    reg_str("AppDirectory", NssmSettingKind::ExpandString, ""),
    reg_str_sub("AppExit", NssmSettingKind::ExitAction, "Restart"),
    reg_str_sub("AppEvents", NssmSettingKind::Hook, ""),
    reg_str("AppAffinity", NssmSettingKind::Affinity, "All"),
    reg_multi("AppEnvironment"),
    reg_multi("AppEnvironmentExtra"),
    reg_dword("AppNoConsole", 0),
    reg_str("AppPriority", NssmSettingKind::Priority, "NORMAL_PRIORITY_CLASS"),
    reg_dword("AppRestartDelay", 0),
    reg_str("AppStdin", NssmSettingKind::ExpandString, ""),
    reg_dword("AppStdinShareMode", 2),
    reg_dword("AppStdinCreationDisposition", 3),
    reg_dword("AppStdinFlagsAndAttributes", 128),
    reg_str("AppStdout", NssmSettingKind::ExpandString, ""),
    reg_dword("AppStdoutShareMode", 3),
    reg_dword("AppStdoutCreationDisposition", 4),
    reg_dword("AppStdoutFlagsAndAttributes", 128),
    reg_dword("AppStdoutCopyAndTruncate", 0),
    reg_str("AppStderr", NssmSettingKind::ExpandString, ""),
    reg_dword("AppStderrShareMode", 3),
    reg_dword("AppStderrCreationDisposition", 4),
    reg_dword("AppStderrFlagsAndAttributes", 128),
    reg_dword("AppStderrCopyAndTruncate", 0),
    reg_dword("AppStopMethodSkip", 0),
    reg_dword("AppStopMethodConsole", 1500),
    reg_dword("AppStopMethodWindow", 1500),
    reg_dword("AppStopMethodThreads", 1500),
    reg_dword("AppKillProcessTree", 1),
    reg_dword("AppThrottle", 1500),
    reg_dword("AppRedirectHook", 0),
    reg_dword("AppRotateFiles", 0),
    reg_dword("AppRotateOnline", 0),
    reg_dword("AppRotateSeconds", 0),
    reg_dword("AppRotateBytes", 0),
    reg_dword("AppRotateBytesHigh", 0),
    reg_dword("AppRotateDelay", 0),
    reg_dword("AppTimestampLog", 0),
    native_multi("DependOnGroup"),
    native_multi("DependOnService"),
    native_str("Description", ""),
    native_str("DisplayName", ""),
    native_multi("Environment"),
    native_str("ImagePath", ""),
    native_str("ObjectName", "LocalSystem"),
    native_str("Name", ""),
    native_str("Start", "SERVICE_AUTO_START"),
    native_str("Type", "SERVICE_WIN32_OWN_PROCESS"),
];

pub fn find_setting(name: &str) -> Option<&'static NssmSettingDescriptor> {
    ALL_SETTINGS
        .iter()
        .find(|item| item.name.eq_ignore_ascii_case(name))
}

pub fn hook_actions_for_event(event: &str) -> &'static [&'static str] {
    match event.to_ascii_lowercase().as_str() {
        "start" => &["Pre", "Post"],
        "stop" => &["Pre"],
        "exit" => &["Post"],
        "power" => &["Change", "Resume"],
        "rotate" => &["Pre", "Post"],
        _ => &[],
    }
}

pub fn is_valid_hook(event: &str, action: &str) -> bool {
    hook_actions_for_event(event)
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(action))
}

pub fn priority_constant(name: &str) -> Option<u32> {
    PRIORITY_CLASSES
        .iter()
        .position(|item| item.eq_ignore_ascii_case(name))
        .map(|idx| PRIORITY_CONSTANTS[idx])
}

pub fn priority_name_from_constant(constant: u32) -> &'static str {
    PRIORITY_CONSTANTS
        .iter()
        .position(|&item| item == constant)
        .map(|idx| PRIORITY_CLASSES[idx])
        .unwrap_or("NORMAL_PRIORITY_CLASS")
}

/// Parses NSSM affinity notation (`""`, `"All"`, `"Default"`, `"*"`, `"0"`, `"0-3"`, `"0,2,4-5"`).
pub fn parse_affinity_mask(text: &str) -> Result<u64, String> {
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("All")
        || trimmed.eq_ignore_ascii_case("Default")
        || trimmed == "*"
    {
        return Ok(0);
    }

    let mut mask = 0u64;
    for part in trimmed.split(',') {
        let item = part.trim();
        if item.is_empty() {
            return Err(format!("Invalid affinity '{text}'."));
        }
        if let Some((first_s, last_s)) = item.split_once('-') {
            if last_s.contains('-') {
                return Err(format!("Invalid affinity '{text}'."));
            }
            let first: u32 = first_s
                .trim()
                .parse()
                .map_err(|_| format!("Invalid affinity '{text}'."))?;
            let last: u32 = last_s
                .trim()
                .parse()
                .map_err(|_| format!("Invalid affinity '{text}'."))?;
            if first > 63 || last > 63 || last < first {
                return Err(format!("Invalid affinity '{text}'."));
            }
            for cpu in first..=last {
                mask |= 1u64 << cpu;
            }
        } else {
            let cpu: u32 = item
                .parse()
                .map_err(|_| format!("Invalid affinity '{text}'."))?;
            if cpu > 63 {
                return Err(format!("Invalid affinity '{text}'."));
            }
            mask |= 1u64 << cpu;
        }
    }
    Ok(mask)
}

/// Formats a 64-bit CPU affinity mask back to NSSM canonical notation.
pub fn format_affinity_mask(mask: u64) -> String {
    if mask == 0 {
        return "All".to_string();
    }
    let mut ranges: Vec<String> = Vec::new();
    let mut cpu = 0u32;
    while cpu < 64 {
        if (mask & (1u64 << cpu)) == 0 {
            cpu += 1;
            continue;
        }
        let first = cpu;
        while cpu + 1 < 64 && (mask & (1u64 << (cpu + 1))) != 0 {
            cpu += 1;
        }
        if cpu == first {
            ranges.push(first.to_string());
        } else if cpu == first + 1 {
            ranges.push(format!("{first},{cpu}"));
        } else {
            ranges.push(format!("{first}-{cpu}"));
        }
        cpu += 1;
    }
    ranges.join(",")
}
