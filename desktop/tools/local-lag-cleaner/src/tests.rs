//! Deterministic unit & contract tests using temporary fixtures (no live destructive operations).

use crate::models::{
    CleanupAction, DiagnosticDomain, LagCleanerOptions, LagDiagnosticSnapshot, LagFinding,
    LagSeverity, SystemContextSnapshot,
};
use crate::time_util::{
    DOTNET_EPOCH_UNIX_TICKS, format_utc_ticks, parse_rfc3339_to_ticks,
};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

fn empty_snapshot() -> LagDiagnosticSnapshot {
    LagDiagnosticSnapshot {
        captured_at_utc: "2026-07-28T00:00:00.0000000Z".to_string(),
        sample_seconds: 5.0,
        logical_processor_count: 8,
        total_cpu_percent: 1.0,
        physical_total_bytes: 64 * GIB,
        physical_used_bytes: 16 * GIB,
        physical_used_percent: 25.0,
        commit_total_bytes: 20 * GIB,
        commit_limit_bytes: 128 * GIB,
        commit_used_percent: 15.625,
        memory_compression_bytes: 0,
        kernel_paged_bytes: 128 * MIB,
        kernel_non_paged_bytes: 256 * MIB,
        kernel_total_bytes: 384 * MIB,
        system_handle_count: 10_000,
        total_handle_count: 100_000,
        process_count: 200,
        thread_count: 2_000,
        uptime_days: 1.0,
        recommendations: vec!["保留报告。".to_string()],
        ..LagDiagnosticSnapshot::default()
    }
}

#[test]
fn time_util_roundtrip_and_dotnet_offsets() {
    assert_eq!(
        parse_rfc3339_to_ticks("1970-01-01T00:00:00Z"),
        Some(DOTNET_EPOCH_UNIX_TICKS)
    );
    let ts = "2026-07-27T08:00:00.1234567Z";
    let ticks = parse_rfc3339_to_ticks(ts).expect("parse utc");
    assert_eq!(format_utc_ticks(ticks), ts);
    let offset = parse_rfc3339_to_ticks("2026-07-27T16:00:00.1234567+08:00").expect("parse +08:00");
    assert_eq!(offset, ticks);
    assert!(parse_rfc3339_to_ticks("not-a-timestamp").is_none());
}

#[test]
fn options_normalize_enforces_ordered_ranges() {
    let normalized = LagCleanerOptions {
        sample_interval_milliseconds: 100,
        cpu_sustained_warning_percent: 95.0,
        cpu_sustained_critical_percent: 20.0,
        disk_latency_warning_milliseconds: 500.0,
        disk_latency_critical_milliseconds: 10.0,
        paged_pool_warning_bytes: 4 * GIB,
        non_paged_pool_warning_bytes: 6 * GIB,
        kernel_pool_critical_bytes: 1,
        system_handle_warning_count: 2_000_000,
        system_handle_critical_count: 1_000,
        process_warning_count: 800,
        process_critical_count: 100,
        ..LagCleanerOptions::default()
    }
    .normalize();

    assert_eq!(normalized.sample_interval_milliseconds, 1_000);
    assert_eq!(normalized.cpu_sustained_critical_percent, 95.0);
    assert_eq!(normalized.disk_latency_critical_milliseconds, 500.0);
    assert_eq!(normalized.kernel_pool_critical_bytes, 6 * GIB);
    assert_eq!(normalized.system_handle_critical_count, 2_000_000);
    assert_eq!(normalized.process_critical_count, 800);
}

#[test]
fn cleanup_action_wire_format_and_rejects_integers() {
    assert_eq!(
        serde_json::to_string(&CleanupAction::WeFlow).unwrap(),
        "\"we-flow\""
    );
    assert_eq!(
        serde_json::to_string(&CleanupAction::DeliveryOptimization).unwrap(),
        "\"delivery-optimization\""
    );
    assert!(serde_json::from_str::<CleanupAction>("0").is_err());
    assert!(serde_json::from_str::<CleanupAction>("\"unknown\"").is_err());
}

#[test]
fn health_score_caps_domains_and_downweights_leak_cascade() {
    let mut f1 = LagFinding::new(LagSeverity::Critical, "kernel-pool-critical", "内核池", "", "", false, "");
    f1.domain = DiagnosticDomain::KernelDrivers;
    f1.score = 35;

    let mut f2 = LagFinding::new(LagSeverity::Critical, "system-handles-critical", "系统句柄", "", "", false, "");
    f2.domain = DiagnosticDomain::KernelDrivers;
    f2.score = 30;

    let mut f3 = LagFinding::new(LagSeverity::Critical, "process-count-critical", "进程数", "", "", false, "");
    f3.domain = DiagnosticDomain::BackgroundProcesses;
    f3.score = 30;

    let mut f4 = LagFinding::new(LagSeverity::Warning, "mcp-residue", "MCP 残留", "", "", false, "");
    f4.domain = DiagnosticDomain::BackgroundProcesses;
    f4.score = 30;

    let mut snap = empty_snapshot();
    snap.findings = vec![f1, f2, f3, f4];

    assert_eq!(snap.health_score(), 59);
    let dh = snap.domain_health();
    assert_eq!(
        dh.iter()
            .find(|d| d.domain == DiagnosticDomain::KernelDrivers)
            .unwrap()
            .score,
        25
    );
    assert_eq!(
        dh.iter()
            .find(|d| d.domain == DiagnosticDomain::BackgroundProcesses)
            .unwrap()
            .score,
        16
    );
}

#[cfg(feature = "backend")]
mod backend_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use crate::audit::{read_audit_entries, read_rollback_records};
    use crate::cleanup::CleanupCoordinator;
    use crate::crypto_util::{fixed_hex_eq, is_hex, random_id_hex32, random_token_hex8, sha256_hex_lower};
    use crate::mcp::{ProcessAnalysisInput, analyze as analyze_mcp};
    use crate::models::{
        CleanupPlan, CleanupTarget, FileHandleAccessSnapshot, FileHandlePathGroupSnapshot,
        FileSystemFilterSnapshot, FindingConfidence, HandleTypeSnapshot, McpCleanupEvidenceKind,
        McpCleanupGroupEvidence, MeasurementStatus, ProbeCoverage, ProcessBreakdownSnapshot,
        SystemFileHandleAttribution, SystemSignalSummary,
    };
    use crate::report::{to_markdown, write_reports};
    use crate::service::{execute, run};
    use crate::time_util::{TICKS_PER_MINUTE, now_utc_ticks};
    use crate::trend::{apply as apply_trend, apply_history};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "mpt-llc-{prefix}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn shift_minutes(iso: &str, minutes: i64) -> String {
        let base = parse_rfc3339_to_ticks(iso).unwrap();
        format_utc_ticks(base + minutes * TICKS_PER_MINUTE)
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex_lower(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex_lower(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(fixed_hex_eq("A1B2c3d4", "a1b2C3D4"));
        assert!(!fixed_hex_eq("A1B2C3D4", "A1B2C3D5"));
        let id = random_id_hex32().unwrap();
        let tok = random_token_hex8().unwrap();
        assert!(is_hex(&id, 32));
        assert!(is_hex(&tok, 8));
    }

    #[test]
    fn mcp_analyzer_selects_old_idle_orphan_and_preserves_newest() {
        let now = "2026-07-27T08:00:00.0000000Z";
        let procs = vec![
            ProcessAnalysisInput {
                process_id: 10,
                parent_process_id: 1,
                name: "mcp-server".into(),
                start_time_utc: Some(shift_minutes(now, -5)),
                cpu_percent_one_core: 0.0,
                private_bytes: 20_000_000,
                handle_count: 100,
                executable_path: r"C:\tool\mcp-server.exe".into(),
                command_line: "doubao-computer-use-local".into(),
            },
            ProcessAnalysisInput {
                process_id: 11,
                parent_process_id: 10,
                name: "python".into(),
                start_time_utc: Some(shift_minutes(now, -5)),
                cpu_percent_one_core: 0.0,
                private_bytes: 30_000_000,
                handle_count: 120,
                executable_path: r"C:\Python\python.exe".into(),
                command_line: "python worker.py".into(),
            },
            ProcessAnalysisInput {
                process_id: 20,
                parent_process_id: 1,
                name: "mcp-server".into(),
                start_time_utc: Some(shift_minutes(now, -120)),
                cpu_percent_one_core: 0.0,
                private_bytes: 20_000_000,
                handle_count: 100,
                executable_path: r"C:\tool\mcp-server.exe".into(),
                command_line: "doubao-computer-use-local".into(),
            },
            ProcessAnalysisInput {
                process_id: 21,
                parent_process_id: 20,
                name: "python".into(),
                start_time_utc: Some(shift_minutes(now, -120)),
                cpu_percent_one_core: 0.0,
                private_bytes: 30_000_000,
                handle_count: 120,
                executable_path: r"C:\Python\python.exe".into(),
                command_line: "python worker.py".into(),
            },
            ProcessAnalysisInput {
                process_id: 30,
                parent_process_id: 1,
                name: "mcp-server".into(),
                start_time_utc: Some(shift_minutes(now, -180)),
                cpu_percent_one_core: 5.0,
                private_bytes: 20_000_000,
                handle_count: 100,
                executable_path: r"C:\tool\mcp-server.exe".into(),
                command_line: "doubao-computer-use-local".into(),
            },
        ];
        let opts = LagCleanerOptions {
            preserve_newest_mcp_groups: 1,
            stale_mcp_minutes: 30,
            idle_mcp_core_percent_threshold: 2.0,
            ..LagCleanerOptions::default()
        };
        let groups = analyze_mcp(&procs, &opts, now);
        assert_eq!(groups.len(), 3);
        assert!(!groups.iter().find(|g| g.root_process_id == 10).unwrap().is_cleanup_candidate);
        let cand = groups.iter().find(|g| g.root_process_id == 20).unwrap();
        assert!(cand.is_cleanup_candidate);
        assert_eq!(cand.process_ids, vec![20, 21]);
        assert_eq!(cand.cleanup_evidence, McpCleanupEvidenceKind::OrphanedParent);
        assert_eq!(cand.evidence_confidence, FindingConfidence::High);
        assert!(!groups.iter().find(|g| g.root_process_id == 30).unwrap().is_cleanup_candidate);
    }

    #[test]
    fn mcp_analyzer_trusted_vs_untrusted_same_parent_replacement() {
        let now = "2026-07-28T08:00:00.0000000Z";
        let opts = LagCleanerOptions {
            preserve_newest_mcp_groups: 1,
            stale_mcp_minutes: 30,
            idle_mcp_core_percent_threshold: 2.0,
            ..LagCleanerOptions::default()
        };
        let trusted = vec![
            ProcessAnalysisInput {
                process_id: 1,
                parent_process_id: 0,
                name: "codex".into(),
                start_time_utc: Some(shift_minutes(now, -300)),
                cpu_percent_one_core: 0.0,
                private_bytes: 100_000_000,
                handle_count: 100,
                executable_path: r"C:\tool\codex.exe".into(),
                command_line: "codex".into(),
            },
            ProcessAnalysisInput {
                process_id: 20,
                parent_process_id: 1,
                name: "mcp-server".into(),
                start_time_utc: Some(shift_minutes(now, -180)),
                cpu_percent_one_core: 0.0,
                private_bytes: 20_000_000,
                handle_count: 100,
                executable_path: r"C:\tool\mcp-server.exe".into(),
                command_line: "doubao-computer-use-local".into(),
            },
            ProcessAnalysisInput {
                process_id: 30,
                parent_process_id: 1,
                name: "mcp-server".into(),
                start_time_utc: Some(shift_minutes(now, -5)),
                cpu_percent_one_core: 0.0,
                private_bytes: 20_000_000,
                handle_count: 100,
                executable_path: r"C:\tool\mcp-server.exe".into(),
                command_line: "doubao-computer-use-local".into(),
            },
        ];
        let g = analyze_mcp(&trusted, &opts, now);
        let old = g.iter().find(|x| x.root_process_id == 20).unwrap();
        assert!(old.is_cleanup_candidate);
        assert_eq!(old.cleanup_evidence, McpCleanupEvidenceKind::SupersededByNewerSameParent);
        assert_eq!(old.evidence_confidence, FindingConfidence::Medium);
        assert_eq!(old.superseding_sessions.len(), 1);

        let mut untrusted = trusted;
        untrusted[0].name = "random-launcher".into();
        let g2 = analyze_mcp(&untrusted, &opts, now);
        let old2 = g2.iter().find(|x| x.root_process_id == 20).unwrap();
        assert!(!old2.is_cleanup_candidate);
        assert_eq!(old2.cleanup_evidence, McpCleanupEvidenceKind::None);
    }

    fn trend_snapshot(offset_idx: i64, handles: u32, kernel_bytes: u64, idle: bool, boot_shift_min: i64) -> LagDiagnosticSnapshot {
        let boot = "2026-07-28T00:00:00.0000000Z";
        let captured = shift_minutes(boot, 12 * 60 + offset_idx * 5);
        let inferred_boot = shift_minutes(boot, boot_shift_min);
        let uptime_ticks = parse_rfc3339_to_ticks(&captured).unwrap() - parse_rfc3339_to_ticks(&inferred_boot).unwrap();
        LagDiagnosticSnapshot {
            captured_at_utc: captured,
            sample_seconds: 8.0,
            uptime_days: uptime_ticks as f64 / (86_400.0 * 10_000_000.0),
            system_handle_count: handles,
            kernel_paged_bytes: kernel_bytes / 2,
            kernel_non_paged_bytes: kernel_bytes - kernel_bytes / 2,
            kernel_total_bytes: kernel_bytes,
            commit_total_bytes: 20 * GIB + (offset_idx as u64) * 32 * MIB,
            process_count: 200 + offset_idx as u32,
            system_context: Some(SystemContextSnapshot {
                user_idle_seconds: if idle { 300.0 } else { 5.0 },
                is_user_idle: idle,
                active_power_plan: "平衡".into(),
                power_source: "交流电".into(),
                startup_entry_count: 5,
                pending_reboot: false,
                os_description: "Windows".into(),
            }),
            ..empty_snapshot()
        }
    }

    #[test]
    fn trend_analyzer_detects_growth_and_ignores_single_spike_and_boot_change() {
        let samples: Vec<_> = (0..4)
            .map(|i| trend_snapshot(i, 100_000 + (i as u32) * 2_000, 2 * GIB + (i as u64) * 32 * MIB, true, 0))
            .collect();
        let analyzed = apply_history(samples[3].clone(), &samples[..3]);
        assert!(analyzed.trend.as_ref().unwrap().available);
        assert!(analyzed.findings.iter().any(|f| f.code == "kernel-growth-trend" && f.severity == LagSeverity::Warning));

        let spike_handles = [100_000u32, 100_000, 900_000, 100_000];
        let spike_kernel = [2 * GIB, 2 * GIB, 8 * GIB, 2 * GIB];
        let spike_samples: Vec<_> = (0..4)
            .map(|i| trend_snapshot(i as i64, spike_handles[i], spike_kernel[i], true, 0))
            .collect();
        let spike_res = apply_history(spike_samples[3].clone(), &spike_samples[..3]);
        assert!(spike_res.trend.as_ref().unwrap().available);
        assert!(!spike_res.findings.iter().any(|f| f.code == "kernel-growth-trend"));

        let cur = trend_snapshot(3, 200_000, 4 * GIB, true, 0);
        let diff_boot: Vec<_> = (0..3)
            .map(|i| trend_snapshot(i, 100_000 + (i as u32) * 50_000, 2 * GIB + (i as u64) * GIB, true, -60))
            .collect();
        assert!(!apply_history(cur.clone(), &diff_boot).trend.unwrap().available);

        let diff_idle: Vec<_> = (0..3)
            .map(|i| trend_snapshot(i, 100_000 + (i as u32) * 50_000, 2 * GIB + (i as u64) * GIB, false, 0))
            .collect();
        assert!(!apply_history(cur, &diff_idle).trend.unwrap().available);

        let b = trend_snapshot(0, 100_000, 2 * GIB, true, 0);
        let c = trend_snapshot(24, 180_000, 4 * GIB, true, 0);
        let two = apply_trend(c, Some(&b));
        assert!(two.trend.as_ref().unwrap().available);
        assert_eq!(two.overall_severity(), LagSeverity::Critical);
    }

    #[test]
    fn report_markdown_and_sanitization() {
        let mut snap = empty_snapshot();
        snap.coverage = vec![
            ProbeCoverage {
                probe: "pdh".into(),
                status: MeasurementStatus::Unavailable,
                message: "unavailable".into(),
            },
        ];
        let md = to_markdown(&snap);
        assert!(md.contains("系统上下文：未采集完整"));
        assert!(md.contains("关键性能计数器未采集完整"));
        assert!(md.contains("不可用"));

        snap.signals = Some(SystemSignalSummary {
            average_cpu_percent: 12.0,
            peak_cpu_percent: 44.0,
            p95_cpu_percent: 31.0,
            ..SystemSignalSummary::default()
        });
        snap.system_context = Some(SystemContextSnapshot {
            user_idle_seconds: 120.0,
            is_user_idle: true,
            active_power_plan: "高性能".into(),
            power_source: "交流电".into(),
            startup_entry_count: 5,
            pending_reboot: false,
            os_description: "Windows".into(),
        });
        snap.process_breakdown = vec![ProcessBreakdownSnapshot {
            name: "svchost".into(),
            known_role: "Delivery Optimization".into(),
            process_count: 12,
            thread_count: 240,
            private_bytes: 512 * MIB,
            working_set_bytes: 768 * MIB,
            handle_count: 4_800,
            cpu_percent_machine: 2.5,
            sample_process_ids: vec![120, 121],
        }];
        snap.system_handle_types = vec![HandleTypeSnapshot {
            object_type_index: 16,
            type_name: "Event".into(),
            system_handle_count: 900_000,
            all_process_handle_count: 1_100_000,
            system_share_percent: 75.0,
        }];
        snap.system_file_handle_access = vec![FileHandleAccessSnapshot {
            granted_access_mask: 0x0010_0080,
            rights: "ReadAttributes+Synchronize".into(),
            handle_count: 800_000,
            share_percent: 88.89,
        }];
        snap.system_file_attribution = Some(SystemFileHandleAttribution {
            total_file_handles: 900_000,
            requested_samples: 512,
            attempted_samples: 512,
            duplicated_samples: 512,
            resolved_path_samples: 480,
            requires_administrator: false,
            summary: "Uniform sample completed.".into(),
            requires_kernel_driver: false,
            native_error_code: 0,
        });
        snap.system_file_path_groups = vec![FileHandlePathGroupSnapshot {
            path_group: r"\Device\HarddiskVolume3\Windows".into(),
            file_kind: "Disk".into(),
            sample_count: 400,
            sample_share_percent: 83.33,
            examples: vec![r"\Device\HarddiskVolume3\Windows\System32\file.dll".into()],
        }];
        snap.file_system_filters = vec![FileSystemFilterSnapshot {
            service_name: "wcifs".into(),
            display_name: "Windows Container Isolation".into(),
            load_order_group: "FSFilter Virtualization".into(),
            altitudes: String::new(),
            driver_path: r"C:\Windows\System32\drivers\wcifs.sys".into(),
            company: "Microsoft".into(),
            version: "10.0".into(),
            running: true,
            is_microsoft: true,
            likelihood: "强相关候选".into(),
            evidence: "WC* Pool Tag".into(),
        }];

        let md2 = to_markdown(&snap);
        let json_str = serde_json::to_string(&snap).unwrap();
        assert!(md2.contains("CPU 统计：平均 12.0%，P95 31.0%，峰值 44.0%"));
        assert!(md2.contains("System 句柄类型拆分"));
        assert!(md2.contains("| Event | 16 | 900,000 | 75.00% | 1,100,000 |"));
        assert!(md2.contains("后台进程拆分"));
        assert!(md2.contains("wcifs"));
        assert!(!json_str.to_ascii_lowercase().contains("commandline"));
        assert!(!json_str.to_ascii_lowercase().contains("executablepath"));
        assert!(!json_str.to_ascii_lowercase().contains("confirmationtoken"));
    }

    #[test]
    fn cleanup_plan_validation_concurrency_and_reversible_rollback() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let tmp = TempDir::new("cleanup");
            let coord = CleanupCoordinator::new(tmp.path());
            let cancel = CancellationToken::new();

            let plan = coord
                .create_plan(CleanupAction::DeliveryOptimization, &empty_snapshot(), None)
                .unwrap();
            assert!(is_hex(&plan.confirmation_token, 8));
            assert!(plan.is_reversible);

            // Wrong token / wrong planId / wrong action / missing restart flag do NOT consume plan.
            assert!(
                coord
                    .validate_pending_plan(Some(&plan.plan_id), Some(plan.action), "00000000", false, true)
                    .is_err()
            );
            assert!(
                coord
                    .validate_pending_plan(
                        Some(&"A".repeat(32)),
                        Some(plan.action),
                        &plan.confirmation_token,
                        false,
                        true
                    )
                    .is_err()
            );
            assert!(
                coord
                    .validate_pending_plan(
                        Some(&plan.plan_id),
                        Some(CleanupAction::WindowsSearch),
                        &plan.confirmation_token,
                        false,
                        true
                    )
                    .is_err()
            );
            assert!(
                coord
                    .validate_pending_plan(
                        Some(&plan.plan_id),
                        Some(plan.action),
                        &plan.confirmation_token,
                        false,
                        false
                    )
                    .is_err()
            );
            assert_eq!(
                coord.try_read_pending_plan().unwrap().plan_id,
                plan.plan_id
            );

            // Reversible cancel + rollback restore (never executes cleanup!).
            let (cancelled, cid, rbid) = coord.cancel_pending_plan(Some(&plan.plan_id)).await.unwrap();
            assert!(cancelled);
            assert_eq!(cid.as_deref(), Some(plan.plan_id.as_str()));
            assert!(coord.try_read_pending_plan().is_none());
            let rb_id = rbid.expect("rollback id created");
            let rb_res = coord.apply_rollback(&rb_id, &cancel).await.unwrap();
            assert_eq!(rb_res["succeeded"], json!(true));
            assert_eq!(coord.try_read_pending_plan().unwrap().plan_id, plan.plan_id);

            // Re-cancelling or calling the same rollback twice fails safely.
            assert!(coord.apply_rollback(&rb_id, &cancel).await.is_err());

            // Missing process target plan is atomically claimed and consumed on preflight failure.
            let missing_pid = i32::MAX - 10;
            let now = now_utc_ticks();
            let proc_plan = CleanupPlan {
                plan_id: random_id_hex32().unwrap(),
                confirmation_token: "A1B2C3D4".into(),
                action: CleanupAction::McpResidue,
                created_at_utc: format_utc_ticks(now),
                expires_at_utc: format_utc_ticks(now + 10 * TICKS_PER_MINUTE),
                targets: vec![CleanupTarget {
                    process_id: missing_pid,
                    start_time_utc_ticks: now - 120 * TICKS_PER_MINUTE,
                    process_name: "mcp-server".into(),
                    kill_process_tree: false,
                    parent_process_id: missing_pid - 1,
                    mcp_group_root_process_id: missing_pid,
                    is_mcp_direct_match: true,
                }],
                scope: "test".into(),
                impact: "test".into(),
                requires_administrator: false,
                may_disconnect_session: false,
                risk: crate::models::RemediationRisk::High,
                is_reversible: false,
                preconditions: vec![],
                verification_plan: String::new(),
                recovery_plan: String::new(),
                mcp_evidence: vec![McpCleanupGroupEvidence {
                    root_process_id: missing_pid,
                    parent_process_id: missing_pid - 1,
                    kind: McpCleanupEvidenceKind::OrphanedParent,
                    confidence: FindingConfidence::High,
                    ..McpCleanupGroupEvidence::default()
                }],
            };
            coord.write_raw_plan_for_test(&proc_plan).unwrap();
            let exec_res = coord
                .apply_pending_plan(
                    Some(&proc_plan.plan_id),
                    Some(CleanupAction::McpResidue),
                    "A1B2C3D4",
                    false,
                    false,
                    &cancel,
                )
                .await
                .unwrap();
            assert!(!exec_res.succeeded);
            assert!(coord.try_read_pending_plan().is_none());

            // Verify audit and rollback records exist.
            assert!(!read_audit_entries(tmp.path(), 50).is_empty());
            assert!(!read_rollback_records(tmp.path()).is_empty());

            // RemoteDesktop requires explicit allow_disconnect flag.
            let rdp = coord
                .create_plan(CleanupAction::RemoteDesktop, &empty_snapshot(), Some(Duration::from_secs(60)))
                .unwrap();
            assert!(
                coord
                    .validate_pending_plan(Some(&rdp.plan_id), Some(CleanupAction::RemoteDesktop), &rdp.confirmation_token, false, true)
                    .is_err()
            );
            assert!(
                coord
                    .validate_pending_plan(Some(&rdp.plan_id), Some(CleanupAction::RemoteDesktop), &rdp.confirmation_token, true, true)
                    .is_ok()
            );

            // Concurrent plan writers leave one complete valid pending plan.
            let mut handles = Vec::new();
            for i in 0..8 {
                let dir = tmp.path().to_path_buf();
                let action = if i % 2 == 0 {
                    CleanupAction::DeliveryOptimization
                } else {
                    CleanupAction::WindowsSearch
                };
                handles.push(std::thread::spawn(move || {
                    CleanupCoordinator::new(dir)
                        .create_plan(action, &empty_snapshot(), None)
                        .unwrap()
                        .plan_id
                }));
            }
            let ids: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let pending = coord.try_read_pending_plan().unwrap();
            assert!(ids.contains(&pending.plan_id));
            assert!(is_hex(&pending.confirmation_token, 8));
            assert!(pending.targets.is_empty());
        });
    }

    #[test]
    fn backend_execute_and_run_futures_are_send() {
        fn assert_send<T: Send>(_: &T) {}
        let tmp = TempDir::new("send-check");
        let exec_fut = execute(tmp.path(), "local-lag-cleaner.health", json!({}));
        assert_send(&exec_fut);
        let run_fut = run(tmp.path().to_path_buf(), "idle".into(), CancellationToken::new());
        assert_send(&run_fut);
    }

    #[test]
    fn execute_command_router_strict_validation_and_persistence() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let root = TempDir::new("execute");
            let health = execute(root.path(), "local-lag-cleaner.health", json!({}))
                .await
                .unwrap();
            assert_eq!(health["toolId"], json!("local-lag-cleaner"));

            // Rejects unknown command, unexpected args, numeric expectedAction.
            assert!(
                execute(root.path(), "local-lag-cleaner.unknown", json!({}))
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("command.not-found")
            );
            assert!(
                execute(root.path(), "local-lag-cleaner.health", json!({"extra": true}))
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("validation.failed")
            );
            assert!(
                execute(
                    root.path(),
                    "local-lag-cleaner.cleanup.apply",
                    json!({
                        "planId": "A".repeat(32),
                        "expectedAction": 0,
                        "confirmationToken": "A1B2C3D4"
                    })
                )
                .await
                .unwrap_err()
                .to_string()
                .contains("validation.failed")
            );

            // Empty reads return safe empty values.
            assert_eq!(
                execute(root.path(), "local-lag-cleaner.report.last", json!({}))
                    .await
                    .unwrap(),
                json!({})
            );
            assert_eq!(
                execute(root.path(), "local-lag-cleaner.care.last", json!({}))
                    .await
                    .unwrap(),
                json!({})
            );
            assert_eq!(
                execute(root.path(), "local-lag-cleaner.cleanup.pending", json!({}))
                    .await
                    .unwrap(),
                serde_json::Value::Null
            );
            assert!(
                execute(root.path(), "local-lag-cleaner.scan.file-handles-elevated", json!({}))
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("diagnostic.baseline-required")
            );

            // Fixture report is returned by report.last without triggering sampling.
            let reports_dir = root.path().join("state").join("tools").join("local-lag-cleaner").join("reports");
            write_reports(&empty_snapshot(), &reports_dir).unwrap();
            let loaded = execute(root.path(), "local-lag-cleaner.report.last", json!({}))
                .await
                .unwrap();
            assert_eq!(loaded["snapshot"]["processCount"], json!(200));

            // run() rejects unknown unit, returns Ok if already cancelled.
            let cancelled = CancellationToken::new();
            cancelled.cancel();
            assert!(run(root.path().to_path_buf(), "idle".into(), cancelled).await.is_ok());
            assert!(run(root.path().to_path_buf(), "idle".into(), CancellationToken::new()).await.is_err());
        });
    }

    #[test]
    fn fltmc_fixed_column_parser_handles_locales_spaces_and_unicode() {
        use crate::parsers::{decode_console_bytes, parse_fltmc_instances};

        // English header with spaces inside Volume Name and Instance Name.
        let en = "\u{FEFF}Filter Name                     Volume Name                              Altitude        Instance Name           Frame  VlStatus\r\n\
                  ------------------------------  ---------------------------------------  --------------  ----------------------  -----  --------\r\n\
                  wcifs                           C:\\Users\\Alice Smith\\Data Volume         189900          wcifs Instance Main     0      Attached\r\n\
                  bindflt                         \\Device\\HarddiskVolume3                  409800          bindflt Instance        0\r\n";
        let rows = parse_fltmc_instances(en, "Alice Smith");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].filter_name, "wcifs");
        assert_eq!(rows[0].volume_name, r"C:\Users\%USERNAME%\Data Volume");
        assert_eq!(rows[0].altitude, "189900");
        assert_eq!(rows[0].instance_name, "wcifs Instance Main");
        assert_eq!(rows[0].frame, "0");
        assert_eq!(rows[0].volume_status, "Attached");
        assert_eq!(rows[1].volume_name, r"\Device\HarddiskVolume3");
        assert_eq!(rows[1].volume_status, "");

        // Simplified Chinese locale (CJK multi-byte UTF-8) with spaces in instance name.
        let zh = "筛选器名称            卷名                                 高度        实例名                 框架  状态\n\
                  --------------------  -----------------------------------  ----------  ---------------------  ----  --------\n\
                  wcifs                 C:\\Users\\张三\\容器数据卷             189900      wcifs 中文实例         0     已附加\n";
        let zh_rows = parse_fltmc_instances(zh, "张三");
        assert_eq!(zh_rows.len(), 1);
        assert_eq!(zh_rows[0].filter_name, "wcifs");
        assert_eq!(zh_rows[0].volume_name, r"C:\Users\%USERNAME%\容器数据卷");
        assert_eq!(zh_rows[0].altitude, "189900");
        assert_eq!(zh_rows[0].instance_name, "wcifs 中文实例");
        assert_eq!(zh_rows[0].frame, "0");
        assert_eq!(zh_rows[0].volume_status, "已附加");

        // German locale with accented header (`Höhe`).
        let de = "Filter                Volumename                           Höhe        Instanzname            Frame  VlStatus\n\
                  --------------------  -----------------------------------  ----------  ---------------------  -----  --------\n\
                  WdFilter              \\Device\\HarddiskVolume4              328010      WdFilter Instance      0      Verbunden\n";
        let de_rows = parse_fltmc_instances(de, "");
        assert_eq!(de_rows.len(), 1);
        assert_eq!(de_rows[0].filter_name, "WdFilter");
        assert_eq!(de_rows[0].altitude, "328010");
        assert_eq!(de_rows[0].volume_status, "Verbunden");

        // Unknown localized header falls back to dashed separator column spans.
        let unknown_locale = "FiltreX               NomVolX                              HauteurX    InstX                  FrX   StX\n\
                              --------------------  -----------------------------------  ----------  ---------------------  ----  --------\n\
                              luafv                 \\Device\\HarddiskVolume1              135000      luafv Default          0     OK\n";
        let sep_rows = parse_fltmc_instances(unknown_locale, "");
        assert_eq!(sep_rows.len(), 1);
        assert_eq!(sep_rows[0].instance_name, "luafv Default");

        // Data row whose filter name happens to start with "filter" without header/separator.
        let headerless = "filterguard \\Device\\HarddiskVolume2 260000 FGInstance 0 Attached\n";
        let hl_rows = parse_fltmc_instances(headerless, "");
        assert_eq!(hl_rows.len(), 1);
        assert_eq!(hl_rows[0].filter_name, "filterguard");

        // Malformed altitude and oversized output are rejected safely.
        assert!(parse_fltmc_instances("bad \\Device\\Vol not-a-number inst 0", "").is_empty());
        assert!(parse_fltmc_instances(&"x".repeat(1024 * 1024 + 1), "").is_empty());

        // UTF-8 BOM, UTF-16LE BOM, and UTF-16BE BOM console output decoding.
        assert_eq!(decode_console_bytes(b"\xEF\xBB\xBFwcifs"), "wcifs");
        let mut utf16le = vec![0xFF, 0xFE];
        for cu in "中文".encode_utf16() {
            utf16le.extend_from_slice(&cu.to_le_bytes());
        }
        assert_eq!(decode_console_bytes(&utf16le), "中文");
        let mut utf16be = vec![0xFE, 0xFF];
        for cu in "中文".encode_utf16() {
            utf16be.extend_from_slice(&cu.to_be_bytes());
        }
        assert_eq!(decode_console_bytes(&utf16be), "中文");
    }

    #[test]
    fn gpu_csv_event_xml_and_path_locale_helpers() {
        use crate::models::replace_case_insensitive;
        use crate::parsers::{
            decode_file_access, normalize_drive_root, parse_event_xml, parse_nvidia_smi_csv,
            path_group_of, resolve_driver_path, summarize_stability_events,
        };

        // Quoted comma, escaped quotes, N/A, and malformed row rejection.
        let csv = "\u{FEFF}0, \"NVIDIA RTX \"\"Pro\"\", Ada\", GPU-1, 555.99, 12, [Not Supported], 24576, 1024, N/A\n\
                   bad-index, x, y\n";
        let (gpus, rejected) = parse_nvidia_smi_csv(csv);
        assert_eq!(gpus.len(), 1);
        assert_eq!(rejected, 1);
        assert_eq!(gpus[0].name, "NVIDIA RTX \"Pro\", Ada");
        assert_eq!(gpus[0].gpu_utilization_percent, Some(12.0));
        assert_eq!(gpus[0].memory_utilization_percent, None);
        assert_eq!(gpus[0].temperature_celsius, None);

        // Strict XML tag/attribute boundaries + entity unescaping.
        let xml = "\u{FEFF}<?xml version=\"1.0\"?><Event><System>\
                   <Provider FooName=\"wrong\" Name='Disk &amp; Stor' />\
                   <EventIDFoo>999</EventIDFoo>\
                   <EventID Qualifiers='0'>129</EventID>\
                   <Level>2</Level>\
                   <TimeCreated SystemTime='2026-07-28T01:00:00.0000000Z'/>\
                   </System></Event>";
        let events = parse_event_xml(xml);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].provider, "Disk & Stor");
        assert_eq!(events[0].event_id, 129);
        assert_eq!(events[0].level, 2);
        let cutoff = parse_rfc3339_to_ticks("2026-07-27T12:00:00Z").unwrap();
        let summary = summarize_stability_events(&events, cutoff, "24h");
        assert_eq!(summary.storage_error_count, 1);
        assert_eq!(summary.hardware_error_count, 0);

        // Unicode length-changing case folding (Turkish 'İ') still redacts username.
        assert_eq!(
            replace_case_insensitive(r"C:\İstanbul\Users\Alice\日志.log", "alice", "%USERNAME%"),
            r"C:\İstanbul\Users\%USERNAME%\日志.log"
        );

        // Driver path resolution across NT prefixes, quotes, env vars, and Unicode filenames.
        assert_eq!(
            resolve_driver_path("wcifs", None, r"D:\Windows", None, None),
            r"D:\Windows\System32\drivers\wcifs.sys"
        );
        assert_eq!(
            resolve_driver_path(
                "custom",
                Some(r#""\??\%SystemRoot%\System32\drivers\过滤驱动.sys""#),
                r"E:\Win",
                Some("E:"),
                Some(r"E:\Program Files"),
            ),
            r"E:\Win\System32\drivers\过滤驱动.sys"
        );
        assert_eq!(
            resolve_driver_path("foo", Some("System32/drivers/foo.sys"), r"C:\Windows", None, None),
            r"C:\Windows\System32\drivers\foo.sys"
        );

        // Drive root normalization & extended-length path grouping.
        assert_eq!(normalize_drive_root(r"\\?\d:\Windows\System32"), r"D:\");
        assert_eq!(
            path_group_of(r"\\?\UNC\server\share\dir\file.txt"),
            r"\server\share"
        );
        assert_eq!(
            path_group_of(r"\Device\HarddiskVolume3\Users\张三\file.dat"),
            r"\Device\HarddiskVolume3\Users"
        );
        assert_eq!(
            path_group_of(r"\Device\NamedPipe\mypipe\sub"),
            r"\Device\NamedPipe"
        );
        assert_eq!(
            path_group_of(r"\Device\Mup\nas\vol\dir\file"),
            r"\Device\Mup\nas\vol"
        );
        assert!(decode_file_access(0x0012_0089).starts_with("FileGenericRead ("));
    }

    #[test]
    fn offline_fixture_provider_runs_full_pipeline_and_markdown_escapes_filenames() {
        use crate::models::{DriveSnapshot, GpuSnapshot, SystemSignalSample};
        use crate::parsers::{parse_event_xml, parse_fltmc_instances, summarize_stability_events};
        use crate::providers::{
            DiagnosticSnapshotInputs, FixtureDiagnosticProvider, ProviderProcessRecord,
            scan_with_provider,
        };

        let cancel = CancellationToken::new();
        let captured = "2026-07-28T12:00:00.0000000Z".to_string();
        let required_probes = [
            "pdh",
            "drive-space",
            "user-idle",
            "pending-reboot",
            "startup-items",
            "reliability-events",
            "window-responsiveness",
        ];
        let coverage: Vec<ProbeCoverage> = required_probes
            .iter()
            .map(|p| ProbeCoverage {
                probe: (*p).to_string(),
                status: MeasurementStatus::Available,
                message: "fixture ok".to_string(),
            })
            .collect();
        let sample = SystemSignalSample {
            captured_at_utc: captured.clone(),
            total_cpu_percent: 8.0,
            processor_queue_length: 1.0,
            context_switches_per_second: 1200.0,
            dpc_percent: 0.3,
            interrupt_percent: 0.2,
            pages_input_per_second: 1.0,
            page_reads_per_second: 1.0,
            disk_busy_percent: 4.0,
            disk_latency_milliseconds: 1.5,
            disk_queue_length: 0.2,
            disk_bytes_per_second: 2048.0,
        };
        let healthy_inputs = DiagnosticSnapshotInputs {
            captured_at_utc: captured.clone(),
            sample_seconds: 5.0,
            logical_processor_count: 8,
            physical_total_bytes: 64 * GIB,
            physical_available_bytes: 48 * GIB,
            commit_total_bytes: 20 * GIB,
            commit_limit_bytes: 128 * GIB,
            kernel_paged_bytes: 256 * MIB,
            kernel_non_paged_bytes: 256 * MIB,
            kernel_total_bytes: 512 * MIB,
            total_handle_count: 50_000,
            process_count: 150,
            thread_count: 1_500,
            uptime_days: 2.0,
            processes: vec![ProviderProcessRecord {
                public: crate::models::ProcessSnapshot {
                    process_id: 4,
                    name: "System".into(),
                    handle_count: 5_000,
                    thread_count: 120,
                    ..crate::models::ProcessSnapshot::default()
                },
                ..ProviderProcessRecord::default()
            }],
            signal_samples: vec![sample],
            drives: vec![DriveSnapshot {
                name: "C:\\".into(),
                drive_type: "Fixed".into(),
                total_bytes: 500 * GIB,
                free_bytes: 250 * GIB,
                free_percent: 50.0,
                is_system_drive: true,
            }],
            gpu: GpuSnapshot {
                status: MeasurementStatus::Available,
                adapter: "Fixture GPU".into(),
                utilization_percent: 5.0,
                dedicated_memory_used_bytes: 1 * GIB,
                dedicated_memory_total_bytes: 8 * GIB,
                temperature_celsius: 40.0,
                message: "fixture".into(),
            },
            stability_events: summarize_stability_events(&parse_event_xml(""), 0, "24h"),
            system_context: Some(SystemContextSnapshot {
                user_idle_seconds: 120.0,
                is_user_idle: true,
                active_power_plan: "平衡".into(),
                power_source: "交流电".into(),
                startup_entry_count: 4,
                pending_reboot: false,
                os_description: "Windows".into(),
            }),
            coverage,
            file_system_filter_instances: parse_fltmc_instances(
                "Filter Name   Volume Name      Altitude   Instance Name      Frame   VlStatus\n\
                 ------------  ---------------  ---------  -----------------  ------  --------\n\
                 wcifs         C:\\Data\\卷|名      189900     wcifs Main Inst    0       Attached\n",
                "",
            ),
            ..DiagnosticSnapshotInputs::default()
        };
        let provider = FixtureDiagnosticProvider::new(healthy_inputs.clone());
        let snap = scan_with_provider(&provider, LagCleanerOptions::default(), &[], &cancel)
            .expect("fixture scan");
        assert!(snap.findings.iter().any(|f| f.code == "baseline-healthy"));
        assert_eq!(snap.health_score(), 100);
        let md = to_markdown(&snap);
        assert!(md.contains(r"C:\Data\卷\|名"));

        // Incomplete coverage prevents false baseline-healthy conclusion.
        let mut incomplete = healthy_inputs;
        incomplete.coverage.retain(|c| c.probe != "pdh");
        incomplete.signal_samples.clear();
        let snap_inc = scan_with_provider(
            &FixtureDiagnosticProvider::new(incomplete),
            LagCleanerOptions::default(),
            &[],
            &cancel,
        )
        .expect("incomplete fixture scan");
        assert!(
            snap_inc
                .findings
                .iter()
                .any(|f| f.code == "diagnostic-coverage-incomplete")
        );
        assert!(!snap_inc.findings.iter().any(|f| f.code == "baseline-healthy"));

        // Markdown escapes embedded newlines in Windows filenames/descriptions.
        let mut nl_snap = snap;
        nl_snap.file_system_filters = vec![FileSystemFilterSnapshot {
            service_name: "bad\r\nfilter".into(),
            display_name: "line1\nline2|col".into(),
            ..FileSystemFilterSnapshot::default()
        }];
        let nl_md = to_markdown(&nl_snap);
        assert!(nl_md.contains("| bad filter |"));
        assert!(!nl_md.contains("| bad\r\nfilter |"));
    }

    #[test]
    fn broker_typed_approval_and_rollback_integration_offline() {
        use std::sync::{Arc, Mutex};

        use mpt_broker::audit::AuditLog;
        use mpt_broker::client::{
            BrokerClock, BrokerIdentityProvider, BrokerLaunchError, BrokerLaunchSpec,
            BrokerLauncher, BrokerPolicy,
        };
        use mpt_broker::file_handles::{
            HandleObservation, HandleProbeError, HandleProbeOutput,
            SystemFileHandleDiagnosticExecutor, SystemFileHandleExecutionContext,
            SystemHandleProbe, aggregate_observations,
        };
        use mpt_broker::lag_cleaner::{
            CleanupItemResult as BrokerCleanupItemResult, LocalLagCleanerCleanupExecutor,
            LocalLagCleanerExecutionContext, ServiceCleanupDefinition, ServiceRestarter,
        };
        use mpt_broker::time_util::Timestamp;

        use crate::broker_bridge::{
            BrokerGateway, MptBrokerGateway, build_cleaner_restart_request,
            build_file_handle_request,
        };
        use crate::cleanup::validate_plan_shape;

        struct FixedClock(Timestamp);
        impl BrokerClock for FixedClock {
            fn now_utc(&self) -> Timestamp {
                self.0
            }
        }

        struct FakeIdentity;
        impl BrokerIdentityProvider for FakeIdentity {
            fn current_user_sid(&self) -> Result<String, String> {
                Ok("S-1-5-21-1000-1000-1000-1001".to_string())
            }
            fn protect_request_dir(&self, _dir: &std::path::Path, _sid: &str) -> Result<(), String> {
                Ok(())
            }
            fn set_file_owner_sid(&self, _path: &std::path::Path, _sid: &str) -> Result<(), String> {
                Ok(())
            }
            fn verify_file_owner(&self, _path: &std::path::Path, _sid: &str) -> Result<(), String> {
                Ok(())
            }
        }

        struct FakeRestarter(Arc<Mutex<Vec<String>>>);
        impl ServiceRestarter for FakeRestarter {
            fn restart(&self, def: ServiceCleanupDefinition) -> Vec<BrokerCleanupItemResult> {
                self.0.lock().unwrap().push(def.service_name.to_string());
                vec![BrokerCleanupItemResult {
                    target: def.display_name.to_string(),
                    succeeded: true,
                    message: "simulated restart ok".to_string(),
                }]
            }
        }

        struct FakeProbe;
        impl SystemHandleProbe for FakeProbe {
            fn sample(
                &self,
                _file_type_index: u16,
                expected_file_handles: u64,
                maximum_samples: usize,
            ) -> Result<HandleProbeOutput, HandleProbeError> {
                let groups = aggregate_observations(&[HandleObservation {
                    file_kind: "Disk".to_string(),
                    path: r"\Device\HarddiskVolume3\Windows\System32\ntdll.dll".to_string(),
                }]);
                Ok(HandleProbeOutput {
                    total_file_handles: expected_file_handles,
                    requested_samples: maximum_samples.min(1) as i32,
                    attempted_samples: maximum_samples.min(1) as i32,
                    duplicated_samples: maximum_samples.min(1) as i32,
                    resolved_path_samples: 1,
                    debug_privilege_enabled: true,
                    requires_kernel_driver: false,
                    native_error_code: 0,
                    summary: "offline fixture handle attribution".to_string(),
                    groups,
                    filter_instances: vec![mpt_broker::FileSystemFilterInstanceSnapshot {
                        filter_name: "wcifs".to_string(),
                        volume_name: r"\Device\HarddiskVolume3".to_string(),
                        altitude: "189900".to_string(),
                        instance_name: "wcifs Instance".to_string(),
                        frame: "0".to_string(),
                        volume_status: "Attached".to_string(),
                    }],
                })
            }
        }

        struct InProcBrokerLauncher {
            audit_path: PathBuf,
            broker_exe: PathBuf,
            req_dir: PathBuf,
            state_dir: PathBuf,
            stop_root: PathBuf,
            now: Timestamp,
            restarted: Arc<Mutex<Vec<String>>>,
        }

        impl BrokerLauncher for InProcBrokerLauncher {
            fn launch_elevated_gui(
                &self,
                spec: &BrokerLaunchSpec,
                _cancel: Option<&std::sync::atomic::AtomicBool>,
            ) -> Result<i32, BrokerLaunchError> {
                let audit = AuditLog::new(&self.audit_path, None)
                    .map_err(|err| BrokerLaunchError::Failed(err.to_string()))?;
                match (
                    spec.args.first().map(String::as_str),
                    spec.args.get(1).map(String::as_str),
                ) {
                    (Some("cleanup"), Some("local-lag-cleaner")) => {
                        let ctx = LocalLagCleanerExecutionContext {
                            restarter: Arc::new(FakeRestarter(Arc::clone(&self.restarted))),
                            broker_executable_path: self.broker_exe.clone(),
                            request_directory: self.req_dir.clone(),
                            expected_state_directory: self.state_dir.clone(),
                            is_elevated: true,
                            now: self.now,
                            require_windows: false,
                            use_named_semaphore: false,
                            reparse_stop_root: Some(self.stop_root.clone()),
                        };
                        Ok(LocalLagCleanerCleanupExecutor::execute(
                            &spec.args[2..],
                            &audit,
                            &ctx,
                        ))
                    }
                    (Some("diagnostics"), Some("file-handles")) => {
                        let ctx = SystemFileHandleExecutionContext {
                            probe: Arc::new(FakeProbe),
                            broker_executable_path: self.broker_exe.clone(),
                            request_directory: self.req_dir.clone(),
                            now: self.now,
                            require_windows: false,
                            use_named_semaphore: false,
                            reparse_stop_root: Some(self.stop_root.clone()),
                        };
                        Ok(SystemFileHandleDiagnosticExecutor::execute(
                            &spec.args[2..],
                            &audit,
                            &ctx,
                        ))
                    }
                    _ => Err(BrokerLaunchError::Failed("unexpected broker route".into())),
                }
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let root = TempDir::new("broker-int");
            let data_dir = root.path().join("state").join("tools").join("local-lag-cleaner");
            let reports_dir = data_dir.join("reports");
            let req_base = root.path().join("broker-requests");
            let req_dir = req_base.join("local-lag-cleaner");
            let audit_path = root.path().join("broker-audit.jsonl");
            let broker_exe = root.path().join("mpt-broker.exe");
            std::fs::create_dir_all(&data_dir).unwrap();
            std::fs::write(&broker_exe, b"MZ-offline-broker-fixture").unwrap();

            let now = Timestamp::now_utc();
            let restarted = Arc::new(Mutex::new(Vec::new()));
            let policy = BrokerPolicy {
                require_windows: false,
                require_gui_pe: false,
                require_trusted_location: false,
                require_user_identity: true,
                reparse_stop_root: Some(root.path().to_path_buf()),
                ..BrokerPolicy::default()
            };
            let gateway: Arc<dyn BrokerGateway> = Arc::new(MptBrokerGateway::with_components(
                broker_exe.clone(),
                req_base.clone(),
                audit_path.clone(),
                None,
                policy,
                Arc::new(InProcBrokerLauncher {
                    audit_path: audit_path.clone(),
                    broker_exe,
                    req_dir,
                    state_dir: data_dir.clone(),
                    stop_root: root.path().to_path_buf(),
                    now,
                    restarted: Arc::clone(&restarted),
                }),
                Arc::new(FakeIdentity),
                Arc::new(FixedClock(now)),
            ));

            // Request builders enforce allowlists and explicit consent.
            assert!(
                build_cleaner_restart_request(
                    &data_dir,
                    &"a".repeat(32),
                    CleanupAction::McpResidue,
                    "A1B2C3D4",
                    false,
                    true,
                    "r",
                )
                .is_err()
            );
            assert!(
                build_cleaner_restart_request(
                    &data_dir,
                    &"a".repeat(32),
                    CleanupAction::RemoteDesktop,
                    "A1B2C3D4",
                    false,
                    true,
                    "r",
                )
                .is_err()
            );
            assert!(build_file_handle_request(0, 100, 16, "r").is_err());
            assert!(build_file_handle_request(37, 100, 513, "r").is_err());

            // validate_plan_shape rejects expires <= created.
            let coord = CleanupCoordinator::new(&data_dir);
            let mut bad_plan = coord
                .create_plan(CleanupAction::DeliveryOptimization, &empty_snapshot(), None)
                .unwrap();
            bad_plan.expires_at_utc = bad_plan.created_at_utc.clone();
            assert!(validate_plan_shape(&bad_plan).is_err());

            // End-to-end service restart via typed mpt-broker gateway consumes plan once.
            let plan = coord
                .create_plan(CleanupAction::DeliveryOptimization, &empty_snapshot(), None)
                .unwrap();
            let res = crate::service::execute_with_broker(
                root.path(),
                "local-lag-cleaner.cleanup.apply",
                json!({
                    "planId": plan.plan_id,
                    "expectedAction": "delivery-optimization",
                    "confirmationToken": plan.confirmation_token,
                    "allowServiceRestart": true,
                    "allowDisconnect": false
                }),
                Arc::clone(&gateway),
            )
            .await
            .expect("broker service restart");
            assert_eq!(res["succeeded"], json!(true));
            assert_eq!(*restarted.lock().unwrap(), vec!["DoSvc".to_string()]);
            assert!(coord.try_read_pending_plan().is_none());

            // Replay attempt is rejected and does not invoke restarter again.
            assert!(
                crate::service::execute_with_broker(
                    root.path(),
                    "local-lag-cleaner.cleanup.apply",
                    json!({
                        "planId": plan.plan_id,
                        "expectedAction": "delivery-optimization",
                        "confirmationToken": plan.confirmation_token,
                        "allowServiceRestart": true
                    }),
                    Arc::clone(&gateway),
                )
                .await
                .is_err()
            );
            assert_eq!(restarted.lock().unwrap().len(), 1);

            // End-to-end elevated file-handle diagnostic via typed mpt-broker gateway.
            let mut base_snap = empty_snapshot();
            base_snap.system_handle_types = vec![HandleTypeSnapshot {
                object_type_index: 37,
                type_name: "File".into(),
                system_handle_count: 120_000,
                all_process_handle_count: 150_000,
                system_share_percent: 80.0,
            }];
            write_reports(&base_snap, &reports_dir).unwrap();
            let diag_res = crate::service::execute_with_broker(
                root.path(),
                "local-lag-cleaner.scan.file-handles-elevated",
                json!({}),
                Arc::clone(&gateway),
            )
            .await
            .expect("broker file handle diag");
            assert_eq!(diag_res["debugPrivilegeEnabled"], json!(true));
            assert_eq!(
                diag_res["snapshot"]["fileSystemFilterInstances"][0]["filterName"],
                json!("wcifs")
            );
            assert_eq!(
                diag_res["snapshot"]["systemFileAttribution"]["resolvedPathSamples"],
                json!(1)
            );

            // Displaced pending plan is preserved in rollbacks.json when rolling back an older plan.
            let p1 = coord
                .create_plan(CleanupAction::DeliveryOptimization, &empty_snapshot(), None)
                .unwrap();
            let (_, _, rb1) = coord.cancel_pending_plan(Some(&p1.plan_id)).await.unwrap();
            let p2 = coord
                .create_plan(CleanupAction::WindowsSearch, &empty_snapshot(), None)
                .unwrap();
            let cancel = CancellationToken::new();
            coord.apply_rollback(&rb1.unwrap(), &cancel).await.unwrap();
            assert_eq!(coord.try_read_pending_plan().unwrap().plan_id, p1.plan_id);
            assert!(
                read_rollback_records(&data_dir)
                    .iter()
                    .any(|r| r.saved_plan.as_ref().is_some_and(|sp| sp.plan_id == p2.plan_id))
            );

            // ServiceState rollback requires explicit confirmation (`confirmed: true`).
            let svc_rb = crate::audit::record_service_state_rollback(
                &data_dir,
                "fixture service state",
                vec![crate::models::ServiceRollbackItem {
                    service_name: "DoSvc".into(),
                    display_name: "Delivery Optimization".into(),
                    previous_running: true,
                }],
            )
            .unwrap();
            assert!(
                execute(
                    root.path(),
                    "local-lag-cleaner.rollback.apply",
                    json!({ "rollbackId": svc_rb.rollback_id })
                )
                .await
                .unwrap_err()
                .to_string()
                .contains("confirmed=true")
            );

            // Broker audit log contains entries and never leaks confirmation tokens.
            let audit_raw = std::fs::read_to_string(&audit_path).unwrap();
            assert!(audit_raw.contains("service-restart"));
            assert!(audit_raw.contains("system-file-handle-path-sample"));
            assert!(!audit_raw.contains(&plan.confirmation_token));

            // Send-across-await check for new async entrypoints.
            fn assert_send<T: Send>(_: &T) {}
            let exec_broker_fut = crate::service::execute_with_broker(
                root.path(),
                "local-lag-cleaner.health",
                json!({}),
                Arc::clone(&gateway),
            );
            assert_send(&exec_broker_fut);
            let rb_fut = coord.apply_rollback_with_confirmation(&svc_rb.rollback_id, false, &cancel);
            assert_send(&rb_fut);
            let apply_broker_fut = coord.apply_pending_plan_via_broker(
                None,
                None,
                "00000000",
                false,
                false,
                gateway,
                &cancel,
            );
            assert_send(&apply_broker_fut);
        });
    }
}
