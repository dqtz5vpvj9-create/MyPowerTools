use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use mpt_supervisor::{
    EventItem, EventKind, LogItem, LogLevel, ReadinessKind, ReadinessProbe, RestartPolicy,
    StateStore, Supervisor, SupervisorConfig, SupervisorError, UnitCatalog, UnitKind,
    UnitRuntimeState, UnitSpec, UnitState, expand_path, order_by_dependencies, process_alive,
    process_matches_spec, quote_windows_arg,
};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(1);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join("mpt-supervisor-tests")
            .join(format!("{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[tokio::test]
async fn embedded_lifecycle_pid_zero_idempotent_start_generation_and_isolation() {
    let counts: Arc<Mutex<BTreeMap<String, usize>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let tokens: Arc<Mutex<BTreeMap<String, CancellationToken>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let counts_bg = counts.clone();
    let tokens_bg = tokens.clone();

    let sup = Supervisor::new(
        [
            UnitSpec::embedded("alpha.service", "alpha", "Alpha"),
            UnitSpec::embedded("beta.service", "beta", "Beta"),
        ],
        move |id, cancel| {
            let counts = counts_bg.clone();
            let tokens = tokens_bg.clone();
            async move {
                *counts.lock().await.entry(id.clone()).or_insert(0) += 1;
                tokens.lock().await.insert(id, cancel.clone());
                cancel.cancelled().await;
                Ok(())
            }
        },
    );

    let initial = sup.snapshot("alpha.service").unwrap();
    assert_eq!(initial.state, UnitState::Inactive);
    assert_eq!(initial.pid, 0);
    assert_eq!(initial.generation, 0);

    let a1 = sup.start("alpha.service").await.unwrap();
    let b1 = sup.start("beta.service").await.unwrap();
    assert_eq!(a1.state, UnitState::Active);
    assert_eq!(a1.pid, 0);
    assert_eq!(a1.generation, 1);
    assert_eq!(b1.state, UnitState::Active);
    assert_eq!(b1.pid, 0);
    assert_eq!(b1.generation, 1);

    // Wait briefly so both embedded tasks register their tokens.
    tokio::time::sleep(Duration::from_millis(25)).await;

    // Repeated start is idempotent: generation and invocation count stay at 1.
    let a1_again = sup.start("alpha.service").await.unwrap();
    assert_eq!(a1_again.generation, 1);
    assert_eq!(a1_again.pid, 0);
    assert_eq!(*counts.lock().await.get("alpha.service").unwrap(), 1);

    // Case-insensitive unit lookup works.
    assert_eq!(sup.snapshot("ALPHA.SERVICE").unwrap().generation, 1);

    // Restart increments generation and cancels old token.
    let old_alpha_tok = tokens.lock().await.get("alpha.service").unwrap().clone();
    let a2 = sup.restart("alpha.service").await.unwrap();
    assert_eq!(a2.state, UnitState::Active);
    assert_eq!(a2.pid, 0);
    assert_eq!(a2.generation, 2);
    assert!(old_alpha_tok.is_cancelled());

    // Stop of alpha cannot stop beta.
    let beta_tok = tokens.lock().await.get("beta.service").unwrap().clone();
    let a_stopped = sup.stop("alpha.service").await.unwrap();
    assert_eq!(a_stopped.state, UnitState::Inactive);
    assert_eq!(a_stopped.pid, 0);
    assert_eq!(a_stopped.generation, 2);
    assert!(!beta_tok.is_cancelled());
    let b_still = sup.snapshot("beta.service").unwrap();
    assert_eq!(b_still.state, UnitState::Active);
    assert_eq!(b_still.generation, 1);

    // Repeated stop is idempotent.
    let a_stopped_again = sup.stop("alpha.service").await.unwrap();
    assert_eq!(a_stopped_again.state, UnitState::Inactive);

    sup.shutdown().await.unwrap();
    assert_eq!(
        sup.snapshot("beta.service").unwrap().state,
        UnitState::Inactive
    );
    assert!(beta_tok.is_cancelled());

    // Shutdown is idempotent and prevents new starts.
    sup.shutdown().await.unwrap();
    assert!(matches!(
        sup.start("alpha.service").await,
        Err(SupervisorError::ShuttingDown)
    ));
}

#[tokio::test]
async fn concurrent_starts_never_spawn_duplicate_instances() {
    let starts = Arc::new(AtomicUsize::new(0));
    let starts_bg = starts.clone();

    let sup = Supervisor::new(
        [UnitSpec::embedded("singleton.service", "tool", "Singleton")],
        move |_id, cancel| {
            let starts = starts_bg.clone();
            async move {
                starts.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                cancel.cancelled().await;
                Ok(())
            }
        },
    );

    let mut handles = Vec::new();
    for _ in 0..24 {
        let s = sup.clone();
        handles.push(tokio::spawn(async move {
            s.start("singleton.service").await.unwrap()
        }));
    }
    let mut snapshots = Vec::new();
    for h in handles {
        snapshots.push(h.await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert_eq!(starts.load(Ordering::SeqCst), 1);
    for snap in snapshots {
        assert_eq!(snap.pid, 0);
        assert_eq!(snap.generation, 1);
        assert_eq!(snap.state, UnitState::Active);
    }

    sup.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_lifecycle_stress_preserves_invariants_and_never_deadlocks() {
    let specs: Vec<UnitSpec> = (0..4)
        .map(|i| {
            UnitSpec::embedded(
                format!("u{i}.service"),
                format!("t{}", i % 2),
                format!("U{i}"),
            )
        })
        .collect();
    let sup = Supervisor::new(specs, |_id, cancel| async move {
        cancel.cancelled().await;
        Ok(())
    });

    let mut tasks = Vec::new();
    for worker in 0..8 {
        let s = sup.clone();
        tasks.push(tokio::spawn(async move {
            let mut last_gen = [0u64; 4];
            for step in 0..25 {
                let idx = (worker + step) % 4;
                let id = format!("u{idx}.service");
                let snap = match (worker + step) % 5 {
                    0 => s.start(&id).await.unwrap(),
                    1 => s.restart(&id).await.unwrap(),
                    2 => s.stop(&id).await.unwrap(),
                    3 => s.snapshot(&id).unwrap(),
                    _ => {
                        let all = s.list();
                        assert_eq!(all.len(), 4);
                        all.into_iter().find(|x| x.unit_id == id).unwrap()
                    }
                };
                assert_eq!(snap.pid, 0);
                assert!(snap.generation >= last_gen[idx]);
                last_gen[idx] = snap.generation;
            }
        }));
    }

    for t in tasks {
        t.await.unwrap();
    }

    sup.shutdown().await.unwrap();
    for snap in sup.list() {
        assert_eq!(snap.state, UnitState::Inactive);
        assert_eq!(snap.pid, 0);
    }
}

#[tokio::test]
async fn factory_and_async_panics_are_contained_and_follow_restart_policy() {
    let factory_attempt = Arc::new(AtomicUsize::new(0));
    let async_attempt = Arc::new(AtomicUsize::new(0));
    let healthy_runs = Arc::new(AtomicUsize::new(0));
    let fa = factory_attempt.clone();
    let aa = async_attempt.clone();
    let hr = healthy_runs.clone();

    let sup = Supervisor::new(
        [
            UnitSpec::embedded("factory-panic.service", "t", "Factory Panic")
                .with_restart_policy(RestartPolicy::new(2, Duration::from_millis(20))),
            UnitSpec::embedded("async-panic.service", "t", "Async Panic")
                .with_restart_policy(RestartPolicy::new(2, Duration::from_millis(15))),
            UnitSpec::embedded("healthy.service", "t", "Healthy"),
        ],
        move |id, cancel| {
            if id == "factory-panic.service" {
                let n = fa.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    panic!("sync factory boom");
                }
                return Box::pin(async move {
                    cancel.cancelled().await;
                    Ok(())
                })
                    as std::pin::Pin<
                        Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>,
                    >;
            }
            if id == "async-panic.service" {
                let aa = aa.clone();
                return Box::pin(async move {
                    aa.fetch_add(1, Ordering::SeqCst);
                    panic!("async task boom");
                });
            }
            hr.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                cancel.cancelled().await;
                Ok(())
            })
        },
    );

    let _ = sup.start("healthy.service").await.unwrap();
    let _ = sup.start("factory-panic.service").await.unwrap();
    let _ = sup.start("async-panic.service").await.unwrap();

    // Wait for factory-panic to recover and async-panic to exhaust 2 restarts (3 total runs).
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let fp = sup.snapshot("factory-panic.service").unwrap();
        let ap = sup.snapshot("async-panic.service").unwrap();
        if fp.state == UnitState::Active && fp.generation >= 2 && ap.state == UnitState::Failed {
            break;
        }
        assert!(Instant::now() < deadline, "timed out: fp={fp:?}, ap={ap:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let fp = sup.snapshot("factory-panic.service").unwrap();
    assert_eq!(fp.pid, 0);
    assert_eq!(fp.generation, 2);
    assert_eq!(factory_attempt.load(Ordering::SeqCst), 2);

    let ap = sup.snapshot("async-panic.service").unwrap();
    assert_eq!(ap.exit_code, Some(101));
    assert_eq!(ap.restart_count, 2);
    assert_eq!(async_attempt.load(Ordering::SeqCst), 3);
    assert!(
        ap.last_error
            .as_deref()
            .is_some_and(|m| m.contains("async task boom") && m.contains("restart limit reached"))
    );

    // Check panic exit events were recorded.
    let exits = sup
        .events_since(0, Some("async-panic.service"), None)
        .unwrap()
        .events;
    assert!(
        exits
            .iter()
            .any(|e| e.event_type == EventKind::Exit && e.payload["panicked"] == true)
    );

    // Healthy sibling stayed untouched.
    let healthy = sup.snapshot("healthy.service").unwrap();
    assert_eq!(healthy.state, UnitState::Active);
    assert_eq!(healthy.generation, 1);
    assert_eq!(healthy_runs.load(Ordering::SeqCst), 1);

    // Explicit start after Failed resets restart budget.
    let _ = sup.start("async-panic.service").await.unwrap();
    let ap_reset = sup.snapshot("async-panic.service").unwrap();
    assert_eq!(ap_reset.restart_count, 0);

    sup.shutdown().await.unwrap();
}

#[tokio::test]
async fn healthy_window_resets_restart_count_and_stop_cancels_pending_restart() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_bg = attempts.clone();
    let trigger = Arc::new(tokio::sync::Notify::new());
    let trigger_bg = trigger.clone();

    let sup = Supervisor::new(
        [
            UnitSpec::embedded("flaky.service", "t", "Flaky").with_restart_policy(
                RestartPolicy::new(1, Duration::from_millis(20))
                    .with_healthy_window(Duration::from_millis(80)),
            ),
            UnitSpec::embedded("pending.service", "t", "Pending")
                .with_restart_policy(RestartPolicy::new(3, Duration::from_millis(500))),
        ],
        move |id, cancel| {
            if id == "flaky.service" {
                let n = attempts_bg.fetch_add(1, Ordering::SeqCst);
                let trig = trigger_bg.clone();
                return Box::pin(async move {
                    if n == 0 {
                        anyhow::bail!("initial failure");
                    }
                    if n == 1 {
                        trig.notified().await;
                        anyhow::bail!("second failure after healthy window");
                    }
                    cancel.cancelled().await;
                    Ok(())
                })
                    as std::pin::Pin<
                        Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>,
                    >;
            }
            Box::pin(async move {
                anyhow::bail!("immediate crash");
            })
        },
    );

    let _ = sup.start("flaky.service").await.unwrap();
    // Wait for first restart to be active for longer than the 80ms healthy window.
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert_eq!(
        sup.snapshot("flaky.service").unwrap().state,
        UnitState::Active
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 2);

    // Trigger second crash — restart count must reset and restart once more!
    trigger.notify_one();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        sup.snapshot("flaky.service").unwrap().state,
        UnitState::Active
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    // Pending restart timer is cancelled immediately by stop().
    let _ = sup.start("pending.service").await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        sup.snapshot("pending.service").unwrap().state,
        UnitState::Degraded
    );
    let stopped = sup.stop("pending.service").await.unwrap();
    assert_eq!(stopped.state, UnitState::Inactive);
    let gen_after_stop = stopped.generation;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let still_stopped = sup.snapshot("pending.service").unwrap();
    assert_eq!(still_stopped.state, UnitState::Inactive);
    assert_eq!(still_stopped.generation, gen_after_stop);

    sup.shutdown().await.unwrap();
}

#[tokio::test]
async fn stop_timeout_aborts_unresponsive_embedded_task() {
    // An immediate stop may cancel the factory before the worker first runs.
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let worker = entered.clone();
    let sup = Supervisor::new(
        [UnitSpec::embedded("stubborn.service", "t", "Stubborn")
            .with_stop_timeout(Duration::from_millis(80))],
        move |_id, _cancel| {
            let worker = worker.clone();
            async move {
                worker.notify_one();
                std::future::pending::<()>().await;
                Ok(())
            }
        },
    );

    let started = sup.start("stubborn.service").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered.notified()).await.unwrap();
    assert_eq!(started.state, UnitState::Active);

    let t0 = Instant::now();
    let stopped = sup.stop("stubborn.service").await.unwrap();
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert_eq!(stopped.state, UnitState::Inactive);
    assert!(
        stopped
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("timed out"))
    );

    sup.shutdown().await.unwrap();
}

#[tokio::test]
async fn nonblocking_readiness_cancel_and_degraded_refresh() {
    // Reserve an ephemeral port and drop it so initial probe fails cleanly.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);

    let config = SupervisorConfig {
        wait_for_readiness_on_start: false,
        ..SupervisorConfig::default()
    };
    let sup = Supervisor::with_config(
        config,
        [
            UnitSpec::embedded("slow.service", "t", "Slow").with_readiness(ReadinessProbe::tcp(
                addr.to_string(),
                Duration::from_secs(5),
            )),
            UnitSpec::embedded("fast.service", "t", "Fast"),
            UnitSpec::embedded("degraded.service", "t", "Degraded").with_readiness(
                ReadinessProbe::tcp(addr.to_string(), Duration::from_millis(120)),
            ),
        ],
        |_id, cancel| async move {
            cancel.cancelled().await;
            Ok(())
        },
    )
    .unwrap();

    // Nonblocking start returns immediately in Activating while sibling starts immediately.
    let slow = sup.start("slow.service").await.unwrap();
    assert_eq!(slow.state, UnitState::Activating);
    let fast = sup.start("fast.service").await.unwrap();
    assert_eq!(fast.state, UnitState::Active);

    // Stop cancels the 5-second readiness probe immediately.
    let t0 = Instant::now();
    let slow_stopped = sup.stop("slow.service").await.unwrap();
    assert!(t0.elapsed() < Duration::from_millis(500));
    assert_eq!(slow_stopped.state, UnitState::Inactive);

    // Wait for degraded.service's 120ms probe to time out -> Degraded.
    let _ = sup.start("degraded.service").await.unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    let deg = sup.snapshot("degraded.service").unwrap();
    assert_eq!(deg.state, UnitState::Degraded);
    assert!(!deg.readiness.ok);

    // Start listener on the reserved port and refresh readiness -> Active.
    let _server = TcpListener::bind(addr).await.unwrap();
    let refreshed = sup
        .refresh_readiness_if_degraded("degraded.service")
        .await
        .unwrap();
    assert_eq!(refreshed.state, UnitState::Active);
    assert!(refreshed.readiness.ok);

    sup.shutdown().await.unwrap();
}

#[tokio::test]
async fn bounded_logs_events_replay_and_lag_notifications() {
    let config = SupervisorConfig {
        log_capacity: 5,
        max_log_line_bytes: 12,
        event_capacity: 4,
        ..SupervisorConfig::default()
    };
    let sup = Supervisor::with_config(
        config,
        [
            UnitSpec::embedded("a.service", "tool-a", "A"),
            UnitSpec::embedded("b.service", "tool-b", "B"),
        ],
        |_id, cancel| async move {
            cancel.cancelled().await;
            Ok(())
        },
    )
    .unwrap();

    // Oversized multi-byte UTF-8 truncates safely on a character boundary.
    let entry = sup
        .append_log("a.service", LogLevel::Info, "1234567890éé")
        .unwrap();
    assert!(entry.truncated);
    assert!(entry.message.len() <= 12);

    for i in 0..9 {
        sup.append_log("a.service", LogLevel::Info, &format!("line-{i}"))
            .unwrap();
    }
    let tail = sup.tail_logs("a.service", 3, None).unwrap();
    assert_eq!(tail.len(), 3);
    assert_eq!(tail[0].message, "line-6");
    assert_eq!(tail[2].message, "line-8");

    let page = sup.logs_since("a.service", 0, None).unwrap();
    assert_eq!(page.entries.len(), 5);
    assert_eq!(page.dropped, 5);

    // LogSubscription reports lag, replays retained, then yields live entries.
    let log_cancel = CancellationToken::new();
    let mut log_sub = sup
        .subscribe_logs("a.service", 10, None, log_cancel.clone())
        .unwrap();
    assert!(matches!(log_sub.next().await, Some(LogItem::Entry(_))));
    log_cancel.cancel();

    // Active log subscription receives Lagged when > capacity new lines arrive before next().
    let live_cancel = CancellationToken::new();
    let mut live_sub = sup
        .subscribe_logs("a.service", 0, None, live_cancel.clone())
        .unwrap();
    for i in 0..8 {
        sup.append_log("a.service", LogLevel::Info, &format!("burst-{i}"))
            .unwrap();
    }
    assert!(matches!(
        live_sub.next().await,
        Some(LogItem::Lagged { dropped: 3 })
    ));
    assert!(matches!(live_sub.next().await, Some(LogItem::Entry(_))));
    live_cancel.cancel();

    // Event ring capacity is 4; trigger > 4 transitions across units.
    let _ = sup.start("a.service").await.unwrap();
    let _ = sup.start("b.service").await.unwrap();
    let _ = sup.stop("a.service").await.unwrap();
    let _ = sup.stop("b.service").await.unwrap();
    let ev_page = sup.events_since(0, None, None).unwrap();
    assert_eq!(ev_page.events.len(), 4);
    assert!(ev_page.dropped > 0);

    // Filtered event subscription advances cursor past other units' events.
    let ev_cancel = CancellationToken::new();
    let mut ev_sub = sup
        .subscribe_events(
            sup.current_event_seq(),
            Some("a.service"),
            None,
            ev_cancel.clone(),
        )
        .unwrap();
    let _ = sup.start("b.service").await.unwrap();
    let _ = sup.stop("b.service").await.unwrap();
    let _ = sup.start("a.service").await.unwrap();
    let mut saw_a = false;
    while let Ok(Some(item)) = tokio::time::timeout(Duration::from_millis(200), ev_sub.next()).await
    {
        if let EventItem::Event(evt) = item {
            assert_eq!(evt.unit_id, "a.service");
            saw_a = true;
            break;
        }
    }
    assert!(saw_a);
    assert!(ev_sub.cursor() > 0);
    ev_cancel.cancel();

    sup.shutdown().await.unwrap();
}

#[tokio::test]
async fn scoped_clients_enforce_tool_isolation() {
    let sup = Supervisor::new(
        [
            UnitSpec::embedded("a.service", "tool-a", "A"),
            UnitSpec::embedded("b.service", "tool-b", "B"),
        ],
        |_id, cancel| async move {
            cancel.cancelled().await;
            Ok(())
        },
    );

    let client_a = sup.scoped("TOOL-A");
    assert_eq!(client_a.list().len(), 1);
    assert_eq!(client_a.list()[0].unit_id, "a.service");
    assert!(client_a.start("a.service").await.is_ok());
    assert!(matches!(
        client_a.start("b.service").await,
        Err(SupervisorError::ScopeDenied { .. })
    ));
    assert!(matches!(
        client_a.stop("b.service").await,
        Err(SupervisorError::ScopeDenied { .. })
    ));
    assert!(matches!(
        client_a.restart("b.service").await,
        Err(SupervisorError::ScopeDenied { .. })
    ));
    assert!(matches!(
        client_a.snapshot("b.service"),
        Err(SupervisorError::ScopeDenied { .. })
    ));
    assert!(matches!(
        client_a.tail_logs("b.service", 10),
        Err(SupervisorError::ScopeDenied { .. })
    ));
    assert!(matches!(
        client_a.events_since(0, Some("b.service")),
        Err(SupervisorError::ScopeDenied { .. })
    ));

    let events = client_a.events_since(0, None).unwrap().events;
    assert!(
        events
            .iter()
            .all(|e| e.tool_id.eq_ignore_ascii_case("tool-a"))
    );

    sup.shutdown().await.unwrap();
}

#[tokio::test]
async fn autostart_disabled_activation_policy_and_persisted_config() {
    let tmp = TempDir::new("policy");
    let deploy_root = tmp.path().join("deploy");
    let units_dir = deploy_root.join("units");
    let state_root = tmp.path().join("state");
    let modules_root = tmp.path().join("modules");
    fs::create_dir_all(&units_dir).unwrap();
    fs::create_dir_all(&state_root).unwrap();
    let tool_ui = modules_root
        .join("suite")
        .join("modules")
        .join("alpha")
        .join("ui");
    fs::create_dir_all(&tool_ui).unwrap();
    fs::write(
        tool_ui.join("tool.json"),
        r#"{"toolId":"alpha","ownerModuleId":"alpha-module"}"#,
    )
    .unwrap();
    // Corrupt unrelated tool.json must not block alpha resolution.
    let bad_ui = modules_root.join("broken").join("ui");
    fs::create_dir_all(&bad_ui).unwrap();
    fs::write(bad_ui.join("tool.json"), "{broken json").unwrap();

    fs::write(
        state_root.join("modules.enabled.json"),
        r#"{"DefaultMode":"allowlist","EnabledModules":[],"DisabledModules":["alpha-module"]}"#,
    )
    .unwrap();
    fs::write(
        units_dir.join("alpha.service.json"),
        r#"{"id":"alpha.service","toolId":"alpha","displayName":"Alpha","kind":"embedded","autostart":true}"#,
    )
    .unwrap();

    let cfg = SupervisorConfig {
        deploy_root: Some(deploy_root.clone()),
        state_root: Some(state_root.clone()),
        modules_root: Some(modules_root.clone()),
        ..SupervisorConfig::default()
    };

    let sup = Supervisor::from_catalog(cfg.clone(), |_id, cancel| async move {
        cancel.cancelled().await;
        Ok(())
    })
    .unwrap();

    // Disabled by modules.enabled.json -> reconcile does not autostart and start() refuses.
    sup.reconcile().await.unwrap();
    assert_eq!(
        sup.snapshot("alpha.service").unwrap().state,
        UnitState::Inactive
    );
    let refused = sup.start("alpha.service").await.unwrap();
    assert_eq!(refused.state, UnitState::Inactive);
    assert!(refused.last_error.is_some());

    // Corrupt modules.enabled.json fails closed.
    fs::write(state_root.join("modules.enabled.json"), "{corrupt").unwrap();
    let closed = sup.start("alpha.service").await.unwrap();
    assert_eq!(closed.state, UnitState::Inactive);

    // Enable module -> start succeeds.
    fs::write(
        state_root.join("modules.enabled.json"),
        r#"{"DefaultMode":"allowlist","EnabledModules":["alpha-module"],"DisabledModules":[]}"#,
    )
    .unwrap();
    let active = sup.start("alpha.service").await.unwrap();
    assert_eq!(active.state, UnitState::Active);

    // Disabling unit via supervisor stops it AND persists enabled=false to disk.
    let disabled = sup.set_enabled("alpha.service", false, None).await.unwrap();
    assert_eq!(disabled.state, UnitState::Inactive);
    assert!(!disabled.enabled);
    sup.shutdown().await.unwrap();

    // New supervisor reloading from the same deploy root preserves enabled=false.
    let sup2 = Supervisor::from_catalog(cfg, |_id, cancel| async move {
        cancel.cancelled().await;
        Ok(())
    })
    .unwrap();
    sup2.reconcile().await.unwrap();
    let reloaded = sup2.snapshot("alpha.service").unwrap();
    assert!(!reloaded.enabled);
    assert_eq!(reloaded.state, UnitState::Inactive);
    sup2.shutdown().await.unwrap();
}

#[test]
fn catalog_reload_path_expansion_quoting_ordering_and_legacy_json() {
    // Windows CRT argument quoting parity with BreakawayProcessQuotingTests.
    assert_eq!(quote_windows_arg("--pipe-only"), "--pipe-only");
    assert_eq!(quote_windows_arg(r"C:\Tools\App.exe"), r"C:\Tools\App.exe");
    assert_eq!(quote_windows_arg(""), r#""""#);
    assert_eq!(quote_windows_arg("has space"), r#""has space""#);
    assert_eq!(quote_windows_arg("has\ttab"), "\"has\ttab\"");
    assert_eq!(
        quote_windows_arg(r"C:\Program Files\App\"),
        r#""C:\Program Files\App\\""#
    );
    assert_eq!(quote_windows_arg(r#"say "hi""#), r#""say \"hi\"""#);
    assert_eq!(quote_windows_arg(r#"a\"b"#), r#""a\\\"b""#);

    // Non-rooted executable is never matched by process discovery.
    let rel = UnitSpec::external("sample.service", "sample", "Sample", "dotnet");
    assert!(!process_matches_spec(std::process::id(), &rel));

    // Dependency ordering parity.
    let (ordered, warnings) = order_by_dependencies(&[
        UnitSpec::embedded("c.service", "s", "C").with_depends_on(["b.service"]),
        UnitSpec::embedded("a.service", "s", "A").with_depends_on(["missing.service"]),
        UnitSpec::embedded("b.service", "s", "B").with_depends_on(["a.service"]),
    ]);
    assert!(warnings.is_empty());
    let ids: Vec<&str> = ordered.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["a.service", "b.service", "c.service"]);

    let (cycled, cycle_warnings) = order_by_dependencies(&[
        UnitSpec::embedded("x.service", "s", "X").with_depends_on(["y.service"]),
        UnitSpec::embedded("y.service", "s", "Y").with_depends_on(["x.service"]),
    ]);
    assert!(!cycle_warnings.is_empty());
    assert_eq!(cycled.len(), 2);

    // $TMPDIR expansion parity.
    let expanded = expand_path("$TMPDIR/mypowertools/remote-notifications.core.sock");
    let expected = std::env::temp_dir()
        .join("mypowertools")
        .join("remote-notifications.core.sock");
    assert_eq!(PathBuf::from(expanded), expected);

    // Legacy manifest without explicit "kind" infers External when exec is set.
    let legacy_spec: UnitSpec = serde_json::from_str(
        r#"{
          "id": "test-service-unit",
          "toolId": "test-tool",
          "displayName": "Test Service Unit",
          "exec": "test-service-unit.exe",
          "arguments": [],
          "workingDirectory": "",
          "environment": {},
          "autostart": false,
          "restartPolicy": { "maxRestarts": 2, "backoffMs": 500 },
          "readiness": { "kind": "none", "address": "", "timeoutMs": 3000 },
          "stopTimeoutMs": 3000,
          "dataRoots": [],
          "dependsOn": [],
          "instanceToken": "test-fixture-token"
        }"#,
    )
    .unwrap();
    assert_eq!(legacy_spec.kind, UnitKind::External);
    assert!(legacy_spec.enabled);
    assert_eq!(legacy_spec.readiness.kind, ReadinessKind::None);
    assert_eq!(legacy_spec.restart_policy.max_restarts, 2);
    assert_eq!(
        legacy_spec.restart_policy.backoff,
        Duration::from_millis(500)
    );

    // Catalog torn read preservation, repair, deletion, and POSIX path preservation.
    let tmp = TempDir::new("catalog");
    let units_dir = tmp.path().join("units");
    fs::create_dir_all(&units_dir).unwrap();
    let manifest_path = units_dir.join("sample.service.json");
    fs::write(
        &manifest_path,
        r#"{"id":"sample.service","toolId":"sample","exec":"/opt/sample/sample"}"#,
    )
    .unwrap();

    let catalog = UnitCatalog::new(tmp.path(), None, None, None);
    assert_eq!(catalog.reload(), 1);
    assert_eq!(
        catalog.get("sample.service").unwrap().exec,
        "/opt/sample/sample"
    );

    fs::write(&manifest_path, r#"{"id":"sample.service","exec":"/opt/sam"#).unwrap();
    assert_eq!(catalog.reload(), 1);
    assert_eq!(
        catalog.get("sample.service").unwrap().exec,
        "/opt/sample/sample"
    );

    fs::write(
        &manifest_path,
        r#"{"id":"sample.service","toolId":"sample","exec":"/opt/sample/sample-v2"}"#,
    )
    .unwrap();
    assert_eq!(catalog.reload(), 1);
    assert_eq!(
        catalog.get("sample.service").unwrap().exec,
        "/opt/sample/sample-v2"
    );

    fs::remove_file(&manifest_path).unwrap();
    assert_eq!(catalog.reload(), 0);
    assert!(catalog.get("sample.service").is_none());

    // StateStore atomic save/load/delete and legacy PascalCase compatibility.
    let store = StateStore::new(tmp.path().join("state")).unwrap();
    let legacy_state: UnitRuntimeState = serde_json::from_str(
        r#"{
          "UnitId": "legacy.service",
          "Pid": 12345,
          "InstanceToken": "tok-1",
          "StartedAt": "2026-12-26T03:00:00Z",
          "RestartCount": 1,
          "ProcessStartTimeIso": "2026-12-26T03:00:00.000Z"
        }"#,
    )
    .unwrap();
    store.save(&legacy_state).unwrap();
    let loaded = store.load("legacy.service").unwrap();
    assert_eq!(loaded.pid, 12345);
    assert_eq!(loaded.generation, 0);
    store.delete("legacy.service");
    assert!(store.load("legacy.service").is_none());
}

#[tokio::test]
async fn external_worker_stdout_stderr_detach_and_readopt() {
    let tmp = TempDir::new("external");
    let state_root = tmp.path().join("state");

    #[cfg(windows)]
    let (exec, args) = {
        let find_in_path = |name: &str| -> Option<String> {
            let path_var = std::env::var_os("PATH")?;
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate.to_string_lossy().into_owned());
                }
            }
            None
        };
        let ps = find_in_path("pwsh.exe")
            .or_else(|| find_in_path("powershell.exe"))
            .unwrap_or_else(|| {
                r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".to_owned()
            });
        (
            ps,
            vec![
                "-NoLogo".to_owned(),
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-Command".to_owned(),
                "[Console]::Out.WriteLine('mpt-out-ok'); [Console]::Error.WriteLine('mpt-err-ok'); Start-Sleep -Seconds 20".to_owned(),
            ],
        )
    };
    #[cfg(unix)]
    let (exec, args) = (
        "/bin/sh".to_owned(),
        vec![
            "-c".to_owned(),
            "echo mpt-out-ok; echo mpt-err-ok >&2; sleep 20".to_owned(),
        ],
    );

    let spec = UnitSpec::external("worker.service", "worker", "Worker", exec)
        .with_arguments(args)
        .with_instance_token("ext-token-1")
        .with_stop_timeout(Duration::from_millis(500))
        .with_restart_policy(RestartPolicy::never());

    let cfg = SupervisorConfig {
        state_root: Some(state_root.clone()),
        shutdown_stops_external: false,
        ..SupervisorConfig::default()
    };

    let sup1 = Supervisor::external_with_config(cfg.clone(), [spec.clone()]).unwrap();
    let started = sup1.start("worker.service").await.unwrap();
    assert_eq!(started.state, UnitState::Active);
    assert!(started.pid > 0);
    let pid = started.pid;

    // Wait briefly for stdout & stderr lines to be captured.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let logs = sup1.tail_logs("worker.service", 20, None).unwrap();
        let has_out = logs.iter().any(|l| l.message.contains("mpt-out-ok"));
        let has_err = logs.iter().any(|l| l.message.contains("mpt-err-ok"));
        if has_out && has_err {
            break;
        }
        assert!(Instant::now() < deadline, "logs missing: {logs:?}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // Default shutdown detaches external workers (leaves process alive for re-adoption).
    sup1.shutdown().await.unwrap();
    assert!(process_alive(pid));

    // Replacement supervisor re-adopts the exact same PID without restarting.
    let sup2 = Supervisor::external_with_config(cfg, [spec]).unwrap();
    assert!(sup2.try_readopt("worker.service").await.unwrap());
    let adopted = sup2.snapshot("worker.service").unwrap();
    assert_eq!(adopted.state, UnitState::Active);
    assert_eq!(adopted.pid, pid);

    // Explicit stop_all terminates the adopted worker cleanly.
    sup2.shutdown_and_stop_all().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while process_alive(pid) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(!process_alive(pid));
}
