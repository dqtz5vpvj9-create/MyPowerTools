//! Exact-parity `McpResidueAnalyzer` for identifying stale, idle computer-use MCP sessions.

#![cfg(feature = "backend")]

use std::collections::{HashMap, HashSet};

use crate::models::{
    FindingConfidence, LagCleanerOptions, McpCleanupEvidenceKind, McpProcessGroup,
    McpProcessMember, McpSessionIdentity, contains_ascii_ci, format_f64_1,
};
use crate::time_util::{TICKS_PER_MINUTE, parse_rfc3339_to_ticks};

const DIRECT_MARKERS: [&str; 4] = [
    "doubao-computer-use",
    "doubao_computer_use",
    "computer-use-local",
    "computer_use_local",
];

const BRIDGE_PROCESS_NAMES: [&str; 9] = [
    "python",
    "python3",
    "pythonw",
    "mcp-server",
    "uv",
    "uvx",
    "node",
    "pwsh",
    "powershell",
];

const TRUSTED_LAUNCHING_PROCESS_NAMES: [&str; 11] = [
    "codex",
    "chatgpt",
    "mypowertools.runner",
    "mypowertools.shell.avalonia",
    "code",
    "cursor",
    "claude",
    "doubao",
    "doubao-agent",
    "trae",
    "windsurf",
];

#[derive(Debug, Clone)]
pub struct ProcessAnalysisInput {
    pub process_id: i32,
    pub parent_process_id: i32,
    pub name: String,
    pub start_time_utc: Option<String>,
    pub cpu_percent_one_core: f64,
    pub private_bytes: u64,
    pub handle_count: i32,
    pub executable_path: String,
    pub command_line: String,
}

impl ProcessAnalysisInput {
    pub fn start_ticks(&self) -> Option<i64> {
        self.start_time_utc
            .as_deref()
            .and_then(parse_rfc3339_to_ticks)
    }
}

pub fn analyze(
    processes: &[ProcessAnalysisInput],
    options: &LagCleanerOptions,
    captured_at_utc: &str,
) -> Vec<McpProcessGroup> {
    let options = options.clone().normalize();
    let captured_ticks = parse_rfc3339_to_ticks(captured_at_utc).unwrap_or(0);

    let mut by_id: HashMap<i32, &ProcessAnalysisInput> = HashMap::with_capacity(processes.len());
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for proc_item in processes {
        by_id.insert(proc_item.process_id, proc_item);
        children
            .entry(proc_item.parent_process_id)
            .or_default()
            .push(proc_item.process_id);
    }

    let direct_matches: HashSet<i32> = processes
        .iter()
        .filter(|p| is_direct_match(p))
        .map(|p| p.process_id)
        .collect();
    let mut matched = direct_matches.clone();

    for &direct_pid in &direct_matches {
        let mut current_pid = direct_pid;
        let mut visited_ancestors = HashSet::new();
        while let Some(current) = by_id.get(&current_pid) {
            let Some(parent) = by_id.get(&current.parent_process_id) else {
                break;
            };
            if !is_bridge_process(&parent.name) || !visited_ancestors.insert(parent.process_id) {
                break;
            }
            matched.insert(parent.process_id);
            current_pid = parent.process_id;
        }

        let mut pending_desc = vec![direct_pid];
        while let Some(parent_pid) = pending_desc.pop() {
            let Some(child_ids) = children.get(&parent_pid) else {
                continue;
            };
            for &child_id in child_ids {
                if let Some(child) = by_id.get(&child_id)
                    && (is_bridge_process(&child.name) || direct_matches.contains(&child_id))
                    && matched.insert(child_id)
                {
                    pending_desc.push(child_id);
                }
            }
        }
    }

    let mut roots: Vec<&ProcessAnalysisInput> = matched
        .iter()
        .filter_map(|&pid| {
            let p = by_id.get(&pid)?;
            if matched.contains(&p.parent_process_id) {
                None
            } else {
                Some(*p)
            }
        })
        .collect();
    roots.sort_by(|a, b| {
        b.start_ticks()
            .unwrap_or(i64::MIN)
            .cmp(&a.start_ticks().unwrap_or(i64::MIN))
            .then_with(|| a.process_id.cmp(&b.process_id))
    });

    let mut groups = Vec::with_capacity(roots.len());
    for root in &roots {
        let member_ids = descendants_of(root.process_id, &matched, &children);
        let members: Vec<&ProcessAnalysisInput> =
            member_ids.iter().filter_map(|id| by_id.get(id).copied()).collect();

        let newest = members
            .iter()
            .filter_map(|m| Some((m.start_ticks()?, m.start_time_utc.clone()?)))
            .max_by_key(|(t, _)| *t);
        let has_reliable_age = newest.is_some();
        let (newest_ticks, newest_start_str) = match newest {
            Some((t, s)) => (Some(t), Some(s)),
            None => (None, None),
        };
        let youngest_age = newest_ticks
            .map(|t| ((captured_ticks - t) as f64 / TICKS_PER_MINUTE as f64).max(0.0))
            .unwrap_or(0.0);
        let cpu: f64 = members.iter().map(|m| m.cpu_percent_one_core).sum();
        let old_enough = has_reliable_age && youngest_age >= f64::from(options.stale_mcp_minutes);
        let idle = cpu <= options.idle_mcp_core_percent_threshold;

        let mut newer_same_parent: Vec<&ProcessAnalysisInput> = roots
            .iter()
            .copied()
            .filter(|item| {
                item.parent_process_id == root.parent_process_id
                    && item.process_id != root.process_id
                    && is_strictly_newer(item, root)
            })
            .collect();
        newer_same_parent.sort_by(|a, b| {
            b.start_ticks()
                .unwrap_or(i64::MIN)
                .cmp(&a.start_ticks().unwrap_or(i64::MIN))
        });

        let parent = by_id.get(&root.parent_process_id).copied();
        let parent_still_alive = parent.is_some();
        let has_orphan_evidence = root.parent_process_id <= 0 || !parent_still_alive;
        let newer_for_preservation_count = if has_orphan_evidence {
            roots
                .iter()
                .filter(|item| item.process_id != root.process_id && is_strictly_newer(item, root))
                .count()
        } else {
            newer_same_parent.len()
        };
        let preserved =
            newer_for_preservation_count < options.preserve_newest_mcp_groups as usize;
        let has_trusted_live_parent = parent
            .map(|p| is_trusted_launching_parent(root, p, &matched))
            .unwrap_or(false);
        let has_superseded_evidence = has_trusted_live_parent
            && newer_same_parent.len() >= options.preserve_newest_mcp_groups as usize;

        let evidence = if has_orphan_evidence {
            McpCleanupEvidenceKind::OrphanedParent
        } else if has_superseded_evidence {
            McpCleanupEvidenceKind::SupersededByNewerSameParent
        } else {
            McpCleanupEvidenceKind::None
        };
        let confidence = match evidence {
            McpCleanupEvidenceKind::OrphanedParent => FindingConfidence::High,
            McpCleanupEvidenceKind::SupersededByNewerSameParent => FindingConfidence::Medium,
            McpCleanupEvidenceKind::None => FindingConfidence::Low,
        };
        let candidate =
            !preserved && old_enough && idle && evidence != McpCleanupEvidenceKind::None;

        let superseding_sessions = if has_superseded_evidence {
            newer_same_parent
                .iter()
                .take(options.preserve_newest_mcp_groups as usize)
                .filter_map(|item| {
                    let marker = descendants_of(item.process_id, &matched, &children)
                        .into_iter()
                        .filter(|pid| direct_matches.contains(pid))
                        .find_map(|pid| by_id.get(&pid).copied())?;
                    Some(McpSessionIdentity {
                        root_process_id: item.process_id,
                        parent_process_id: item.parent_process_id,
                        root_process_name: item.name.clone(),
                        root_start_time_utc: item.start_time_utc.clone(),
                        marker_process_id: marker.process_id,
                        marker_parent_process_id: marker.parent_process_id,
                        marker_process_name: marker.name.clone(),
                        marker_start_time_utc: marker.start_time_utc.clone(),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };

        let reason = if preserved {
            if has_orphan_evidence {
                format!(
                    "仍属于全局最新的 {} 组保留会话。",
                    options.preserve_newest_mcp_groups
                )
            } else {
                format!(
                    "同一父进程下仍属于最新的 {} 组保留会话。",
                    options.preserve_newest_mcp_groups
                )
            }
        } else if !has_reliable_age {
            "无法读取完整启动时间，证据不足，禁止自动清理。".to_string()
        } else if !old_enough {
            format!(
                "会话仅存活 {:.0} 分钟，未达到 {} 分钟门槛。",
                youngest_age, options.stale_mcp_minutes
            )
        } else if !idle {
            format!(
                "采样 CPU 为单核 {}%，仍处于活跃状态。",
                format_f64_1(cpu)
            )
        } else {
            match evidence {
                McpCleanupEvidenceKind::OrphanedParent => format!(
                    "高可信孤儿证据：父进程 {} 已退出；已静置 {:.0} 分钟，采样 CPU 为单核 {}%。",
                    root.parent_process_id,
                    youngest_age,
                    format_f64_1(cpu)
                ),
                McpCleanupEvidenceKind::SupersededByNewerSameParent => format!(
                    "中可信同父替代证据：可信父进程 {} 下已有 {} 组更新会话；已静置 {:.0} 分钟，采样 CPU 为单核 {}%。",
                    root.parent_process_id,
                    newer_same_parent.len(),
                    youngest_age,
                    format_f64_1(cpu)
                ),
                McpCleanupEvidenceKind::None => format!(
                    "父进程 {} 仍存活，且同父更新会话不足 {} 组，证据不足。",
                    root.parent_process_id, options.preserve_newest_mcp_groups
                ),
            }
        };

        let mut sorted_pids: Vec<i32> = members.iter().map(|m| m.process_id).collect();
        sorted_pids.sort_unstable();
        let mut sorted_members: Vec<McpProcessMember> = members
            .iter()
            .map(|m| McpProcessMember {
                process_id: m.process_id,
                parent_process_id: m.parent_process_id,
                name: m.name.clone(),
                start_time_utc: m.start_time_utc.clone(),
                is_direct_match: direct_matches.contains(&m.process_id),
            })
            .collect();
        sorted_members.sort_by_key(|m| m.process_id);

        let private_bytes = members.iter().fold(0u64, |acc, m| acc.saturating_add(m.private_bytes));
        let handle_count = members.iter().fold(0i32, |acc, m| acc.saturating_add(m.handle_count.max(0)));

        groups.push(McpProcessGroup {
            root_process_id: root.process_id,
            root_process_name: root.name.clone(),
            root_start_time_utc: root.start_time_utc.clone(),
            process_ids: sorted_pids,
            newest_start_time_utc: newest_start_str,
            youngest_age_minutes: youngest_age,
            cpu_percent_one_core: cpu,
            private_bytes,
            handle_count,
            is_cleanup_candidate: candidate,
            reason,
            parent_process_id: root.parent_process_id,
            parent_process_name: parent.map(|p| p.name.clone()).unwrap_or_default(),
            parent_start_time_utc: parent.and_then(|p| p.start_time_utc.clone()),
            members: sorted_members,
            cleanup_evidence: evidence,
            evidence_confidence: confidence,
            superseding_sessions,
            minimum_cleanup_age_minutes: options.stale_mcp_minutes,
        });
    }

    groups
}

pub fn is_direct_match(process: &ProcessAnalysisInput) -> bool {
    DIRECT_MARKERS.iter().any(|marker| {
        contains_ascii_ci(&process.name, marker)
            || contains_ascii_ci(&process.executable_path, marker)
            || contains_ascii_ci(&process.command_line, marker)
    })
}

pub fn is_trusted_launching_process_name(name: &str) -> bool {
    let trimmed = name.trim();
    let tail = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    let bytes = tail.as_bytes();
    let normalized = if bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe") {
        &tail[..tail.len() - 4]
    } else {
        tail
    };
    TRUSTED_LAUNCHING_PROCESS_NAMES
        .iter()
        .any(|trusted| trusted.eq_ignore_ascii_case(normalized))
}

fn is_bridge_process(name: &str) -> bool {
    let base = file_stem_cross_platform(name);
    BRIDGE_PROCESS_NAMES
        .iter()
        .any(|bridge| bridge.eq_ignore_ascii_case(base))
}

fn file_stem_cross_platform(name: &str) -> &str {
    let tail = name.rsplit(['\\', '/']).next().unwrap_or(name);
    match tail.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => tail,
    }
}

fn is_strictly_newer(candidate: &ProcessAnalysisInput, current: &ProcessAnalysisInput) -> bool {
    matches!(
        (candidate.start_ticks(), current.start_ticks()),
        (Some(c), Some(cur)) if c > cur
    )
}

fn is_trusted_launching_parent(
    root: &ProcessAnalysisInput,
    parent: &ProcessAnalysisInput,
    matched: &HashSet<i32>,
) -> bool {
    parent.process_id > 0
        && parent.process_id != root.process_id
        && !matched.contains(&parent.process_id)
        && !is_bridge_process(&parent.name)
        && is_trusted_launching_process_name(&parent.name)
        && matches!(
            (parent.start_ticks(), root.start_ticks()),
            (Some(pt), Some(rt)) if pt <= rt
        )
}

fn descendants_of(
    root_pid: i32,
    matched: &HashSet<i32>,
    children: &HashMap<i32, Vec<i32>>,
) -> Vec<i32> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut pending = vec![root_pid];
    while let Some(pid) = pending.pop() {
        if !matched.contains(&pid) || !seen.insert(pid) {
            continue;
        }
        result.push(pid);
        if let Some(child_ids) = children.get(&pid) {
            for &child_id in child_ids {
                pending.push(child_id);
            }
        }
    }
    result
}
