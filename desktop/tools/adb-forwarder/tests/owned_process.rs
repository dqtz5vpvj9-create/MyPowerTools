//! Isolated behavioral tests for `OwnedProcessRegistry` and `SystemProcessRunner`
//! owned-tunnel lifecycle. Zero external binaries, zero `kill`/`taskkill` calls,
//! zero unrelated OS process signaling or enumeration, and `CREATE_NO_WINDOW` on Windows.

#[cfg(feature = "backend")]
mod tests {
    use std::io::{self, Read};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use mpt_adb_forwarder::process::{
        BoxFuture, ChildExitState, LongRunningRequest, OwnedChild, OwnedProcessRegistry,
        ProcessRequest, ProcessRunner, SystemProcessRunner,
    };
    use tokio::io::AsyncReadExt;
    use tokio::process::Command;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    #[derive(Default)]
    struct FakeChildState {
        exited: AtomicBool,
        exit_code: Mutex<Option<i32>>,
        kill_calls: AtomicUsize,
        wait_calls: AtomicUsize,
        fail_poll: AtomicBool,
        fail_kill: AtomicBool,
        fail_wait: AtomicBool,
        exit_on_kill_error: AtomicBool,
        dropped: AtomicBool,
        kill_started: Notify,
        release_wait: Notify,
        block_wait: AtomicBool,
    }

    impl FakeChildState {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn mark_exited(&self, code: Option<i32>) {
            *self.exit_code.lock().unwrap() = code;
            self.exited.store(true, Ordering::SeqCst);
        }
    }

    struct FakeChild {
        pid: Option<u32>,
        state: Arc<FakeChildState>,
    }

    impl FakeChild {
        fn new(pid: Option<u32>, state: Arc<FakeChildState>) -> Box<Self> {
            Box::new(Self { pid, state })
        }
    }

    impl Drop for FakeChild {
        fn drop(&mut self) {
            self.state.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl OwnedChild for FakeChild {
        fn id(&self) -> Option<u32> {
            self.pid
        }

        fn try_poll_exit(&mut self) -> io::Result<ChildExitState> {
            if self.state.fail_poll.load(Ordering::SeqCst) {
                return Err(io::Error::other("simulated poll failure"));
            }
            if self.state.exited.load(Ordering::SeqCst) {
                Ok(ChildExitState::Exited(*self.state.exit_code.lock().unwrap()))
            } else {
                Ok(ChildExitState::Running)
            }
        }

        fn start_kill(&mut self) -> io::Result<()> {
            self.state.kill_calls.fetch_add(1, Ordering::SeqCst);
            self.state.kill_started.notify_one();
            if self.state.fail_kill.load(Ordering::SeqCst) {
                if self.state.exit_on_kill_error.load(Ordering::SeqCst) {
                    self.state.mark_exited(Some(0));
                }
                return Err(io::Error::other("simulated kill failure"));
            }
            if !self.state.block_wait.load(Ordering::SeqCst) {
                self.state.mark_exited(Some(-9));
            }
            Ok(())
        }

        fn wait_exit(&mut self) -> BoxFuture<'_, io::Result<Option<i32>>> {
            Box::pin(async move {
                self.state.wait_calls.fetch_add(1, Ordering::SeqCst);
                if self.state.block_wait.load(Ordering::SeqCst) {
                    self.state.release_wait.notified().await;
                    if self.state.fail_wait.load(Ordering::SeqCst) {
                        return Err(io::Error::other("simulated wait failure"));
                    }
                    self.state.mark_exited(Some(0));
                } else if self.state.fail_wait.load(Ordering::SeqCst) {
                    return Err(io::Error::other("simulated wait failure"));
                }
                Ok(*self.state.exit_code.lock().unwrap())
            })
        }
    }

    fn spawn_hidden_self(fixture_test: &str, pipe_stdin: bool) -> tokio::process::Child {
        let exe = std::env::current_exe().expect("current_exe");
        let mut cmd = Command::new(exe);
        cmd.args(["--exact", fixture_test, "--ignored"])
            .stdin(if pipe_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.spawn().expect("spawn test child fixture")
    }

    #[test]
    #[ignore = "child process fixture spawned by owned_process integration tests"]
    fn sleep_child_fixture() {
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[test]
    #[ignore = "child process fixture spawned by owned_process integration tests"]
    fn wait_for_stdin_fixture() {
        let mut buf = [0u8; 1];
        let _ = io::stdin().read(&mut buf);
    }

    #[test]
    fn registry_rejects_invalid_and_duplicate_live_registrations() {
        let registry = OwnedProcessRegistry::new();

        let err_zero = registry
            .register(0, 100, "ssh".into(), FakeChild::new(Some(0), FakeChildState::new()))
            .unwrap_err();
        assert_eq!(err_zero.child.id(), Some(0));

        let err_none = registry
            .register(101, 100, "ssh".into(), FakeChild::new(None, FakeChildState::new()))
            .unwrap_err();
        assert_eq!(err_none.child.id(), None);

        let err_mismatch = registry
            .register(102, 100, "ssh".into(), FakeChild::new(Some(202), FakeChildState::new()))
            .unwrap_err();
        assert_eq!(err_mismatch.child.id(), Some(202));

        let exited_state = FakeChildState::new();
        exited_state.mark_exited(Some(0));
        let err_exited = registry
            .register(103, 100, "ssh".into(), FakeChild::new(Some(103), exited_state))
            .unwrap_err();
        assert_eq!(err_exited.child.id(), Some(103));

        let poll_err_state = FakeChildState::new();
        poll_err_state.fail_poll.store(true, Ordering::SeqCst);
        let err_poll = registry
            .register(
                104,
                100,
                "ssh".into(),
                FakeChild::new(Some(104), poll_err_state.clone()),
            )
            .unwrap_err();
        assert_eq!(err_poll.child.id(), Some(104));
        assert!(err_poll.message.contains("simulated poll failure"));
        assert!(!poll_err_state.dropped.load(Ordering::SeqCst));
        assert_eq!(poll_err_state.kill_calls.load(Ordering::SeqCst), 0);
        drop(err_poll);
        assert!(poll_err_state.dropped.load(Ordering::SeqCst));

        assert!(registry.is_empty());

        let live_state = FakeChildState::new();
        let owned = registry
            .register(105, 1_000, "C:\\Tools\\ssh.exe".into(), FakeChild::new(Some(105), live_state))
            .unwrap();
        assert_eq!(owned.ownership_token.len(), 32);

        let dup_err = registry
            .register(
                105,
                2_000,
                "C:\\Tools\\ssh.exe".into(),
                FakeChild::new(Some(105), FakeChildState::new()),
            )
            .unwrap_err();
        assert_eq!(dup_err.child.id(), Some(105));
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn registry_releases_exited_handles_and_preserves_poll_errors() {
        let registry = OwnedProcessRegistry::new();
        let cancel = CancellationToken::new();

        let exited_state = FakeChildState::new();
        let poll_err_state = FakeChildState::new();

        let exited = registry
            .register(
                201,
                1_000,
                "/usr/bin/ssh".into(),
                FakeChild::new(Some(201), exited_state.clone()),
            )
            .unwrap();
        let err_owned = registry
            .register(
                202,
                1_000,
                "/usr/bin/ssh".into(),
                FakeChild::new(Some(202), poll_err_state.clone()),
            )
            .unwrap();
        assert_eq!(registry.len(), 2);

        exited_state.mark_exited(Some(0));
        poll_err_state.fail_poll.store(true, Ordering::SeqCst);
        assert_eq!(registry.prune_exited(), 1);
        assert!(exited_state.dropped.load(Ordering::SeqCst));
        assert_eq!(registry.len(), 1);
        assert!(registry.get_by_token(&exited.ownership_token).is_none());
        assert!(registry.get_process_identity(201, &cancel).is_none());

        // Transient poll errors must not drop retained handles.
        assert!(!poll_err_state.dropped.load(Ordering::SeqCst));
        assert_eq!(
            registry.get_by_token(&err_owned.ownership_token),
            Some(err_owned.clone())
        );
        assert_eq!(
            registry.get_process_identity(202, &cancel),
            Some(err_owned.clone())
        );

        // Clearing the transient error keeps the handle tracked until it actually exits.
        poll_err_state.fail_poll.store(false, Ordering::SeqCst);
        assert_eq!(registry.prune_exited(), 0);
        assert!(!poll_err_state.dropped.load(Ordering::SeqCst));
        assert_eq!(
            registry.get_by_token(&err_owned.ownership_token),
            Some(err_owned)
        );
        poll_err_state.mark_exited(Some(0));
        assert_eq!(registry.prune_exited(), 1);
        assert!(poll_err_state.dropped.load(Ordering::SeqCst));
        assert!(registry.is_empty());
    }

    #[test]
    fn registry_find_process_ids_matches_solely_owned_entries() {
        let registry = OwnedProcessRegistry::new();
        let cancel = CancellationToken::new();

        let _ = registry
            .register(
                303,
                100,
                "C:\\Tools\\ssh-forward.exe".into(),
                FakeChild::new(Some(303), FakeChildState::new()),
            )
            .unwrap();
        let _ = registry
            .register(
                301,
                101,
                "/usr/bin/ssh".into(),
                FakeChild::new(Some(301), FakeChildState::new()),
            )
            .unwrap();
        let exited = FakeChildState::new();
        let _ = registry
            .register(
                302,
                102,
                "/opt/bin/my.tool.bin".into(),
                FakeChild::new(Some(302), exited.clone()),
            )
            .unwrap();
        let _ = registry
            .register(
                304,
                103,
                "/opt/bin/my.tool.bin".into(),
                FakeChild::new(Some(304), FakeChildState::new()),
            )
            .unwrap();

        assert_eq!(registry.find_process_ids("ssh-forward", &cancel), vec![303]);
        assert_eq!(
            registry.find_process_ids("SSH-FORWARD.EXE", &cancel),
            vec![303]
        );
        assert_eq!(
            registry.find_process_ids("c:/tools/ssh-forward.exe", &cancel),
            vec![303]
        );
        assert_eq!(registry.find_process_ids("ssh", &cancel), vec![301]);
        assert!(registry.find_process_ids("ssh-forward.bat", &cancel).is_empty());
        assert!(registry.find_process_ids("/other/ssh", &cancel).is_empty());
        assert!(registry.find_process_ids("   ", &cancel).is_empty());

        exited.mark_exited(Some(0));
        assert_eq!(registry.find_process_ids("my.tool", &cancel), vec![304]);
        assert!(exited.dropped.load(Ordering::SeqCst));

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(registry.find_process_ids("ssh", &cancelled).is_empty());
        assert!(registry.get_process_identity(301, &cancelled).is_none());
    }

    #[tokio::test]
    async fn registry_stop_by_token_guards_identity_and_handles_pid_reuse() {
        let registry = OwnedProcessRegistry::new();
        let cancel = CancellationToken::new();

        let state_a = FakeChildState::new();
        let owned_a = registry
            .register(
                5000,
                1_000,
                "C:\\Tools\\ssh-forward.exe".into(),
                FakeChild::new(Some(5000), state_a.clone()),
            )
            .unwrap();

        // Simulate child A exiting naturally and OS recycling PID 5000 for launch B.
        state_a.mark_exited(Some(0));
        let state_b = FakeChildState::new();
        let owned_b = registry
            .register(
                5000,
                1_001,
                "C:\\Tools\\ssh-forward.exe".into(),
                FakeChild::new(Some(5000), state_b.clone()),
            )
            .unwrap();
        assert!(state_a.dropped.load(Ordering::SeqCst));
        assert_ne!(owned_a.ownership_token, owned_b.ownership_token);
        assert_eq!(
            registry.get_process_identity(5000, &cancel),
            Some(owned_b.clone())
        );

        // Stale token from launch A MUST NOT touch launch B.
        assert!(!registry.stop_by_token(&owned_a, &cancel).await);
        assert_eq!(state_b.kill_calls.load(Ordering::SeqCst), 0);

        // Mismatched metadata on launch B's token MUST NOT signal launch B.
        let mut wrong_time = owned_b.clone();
        wrong_time.start_time_unix_ms += 1;
        assert!(!registry.stop_by_token(&wrong_time, &cancel).await);

        let mut wrong_exe = owned_b.clone();
        wrong_exe.executable_path = "C:\\Tools\\other.exe".into();
        assert!(!registry.stop_by_token(&wrong_exe, &cancel).await);

        let mut wrong_pid = owned_b.clone();
        wrong_pid.process_id = 5001;
        assert!(!registry.stop_by_token(&wrong_pid, &cancel).await);

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(!registry.stop_by_token(&owned_b, &cancelled).await);
        assert_eq!(state_b.kill_calls.load(Ordering::SeqCst), 0);

        assert!(registry.stop_by_token(&owned_b, &cancel).await);
        assert_eq!(state_b.kill_calls.load(Ordering::SeqCst), 1);
        assert_eq!(state_b.wait_calls.load(Ordering::SeqCst), 1);
        assert!(state_b.dropped.load(Ordering::SeqCst));
        assert!(!registry.stop_by_token(&owned_b, &cancel).await);
    }

    #[tokio::test]
    async fn registry_stop_processes_reaps_exited_ignores_untrusted_and_retains_failures() {
        let registry = OwnedProcessRegistry::new();
        let cancel = CancellationToken::new();

        let exited_state = FakeChildState::new();
        let kill_fail_state = FakeChildState::new();
        kill_fail_state.fail_kill.store(true, Ordering::SeqCst);
        let kill_race_state = FakeChildState::new();
        kill_race_state.fail_kill.store(true, Ordering::SeqCst);
        kill_race_state.exit_on_kill_error.store(true, Ordering::SeqCst);
        let wait_fail_state = FakeChildState::new();
        wait_fail_state.fail_wait.store(true, Ordering::SeqCst);

        let _ = registry
            .register(601, 10, "ssh".into(), FakeChild::new(Some(601), exited_state.clone()))
            .unwrap();
        let _ = registry
            .register(
                602,
                11,
                "ssh".into(),
                FakeChild::new(Some(602), kill_fail_state.clone()),
            )
            .unwrap();
        let _ = registry
            .register(
                603,
                12,
                "ssh".into(),
                FakeChild::new(Some(603), kill_race_state.clone()),
            )
            .unwrap();
        let _ = registry
            .register(
                604,
                13,
                "ssh".into(),
                FakeChild::new(Some(604), wait_fail_state.clone()),
            )
            .unwrap();

        // Child 601 exits right before stop_processes runs.
        exited_state.mark_exited(Some(0));

        let res = registry
            .stop_processes(vec![601, 601, 602, 603, 604, 999_999, 0], &cancel)
            .await;
        assert_eq!(res.stopped_process_ids, vec![601, 603]);
        assert_eq!(res.remaining_process_ids, vec![602, 604, 999_999, 0]);
        assert_eq!(exited_state.kill_calls.load(Ordering::SeqCst), 0);
        assert!(exited_state.dropped.load(Ordering::SeqCst));
        assert!(kill_race_state.dropped.load(Ordering::SeqCst));
        assert_eq!(registry.len(), 2);

        // Once transient errors clear, retry stops and reaps the retained handles.
        kill_fail_state.fail_kill.store(false, Ordering::SeqCst);
        wait_fail_state.fail_wait.store(false, Ordering::SeqCst);
        let retry = registry.stop_processes(vec![602, 604], &cancel).await;
        assert_eq!(retry.stopped_process_ids, vec![602, 604]);
        assert!(retry.remaining_process_ids.is_empty());
        assert!(registry.is_empty());

        // Pre-cancelled stop leaves live handles retained without signaling.
        let keep_state = FakeChildState::new();
        let _ = registry
            .register(605, 14, "ssh".into(), FakeChild::new(Some(605), keep_state.clone()))
            .unwrap();
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let skipped = registry.stop_processes(vec![605], &cancelled).await;
        assert!(skipped.stopped_process_ids.is_empty());
        assert_eq!(skipped.remaining_process_ids, vec![605]);
        assert_eq!(keep_state.kill_calls.load(Ordering::SeqCst), 0);
        assert_eq!(registry.len(), 1);
    }

    #[tokio::test]
    async fn registry_restores_handle_on_dropped_stop_and_guards_concurrent_stops() {
        let registry = Arc::new(OwnedProcessRegistry::new());
        let cancel = CancellationToken::new();
        let state = FakeChildState::new();
        state.block_wait.store(true, Ordering::SeqCst);

        let owned = registry
            .register(701, 100, "ssh".into(), FakeChild::new(Some(701), state.clone()))
            .unwrap();

        // Dropping stop_processes mid-wait must restore the handle back to Idle.
        {
            let reg = Arc::clone(&registry);
            let tok = cancel.clone();
            tokio::select! {
                _ = reg.stop_processes(vec![701], &tok) => panic!("stop should stay blocked"),
                _ = state.kill_started.notified() => {}
            }
        }
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.get_process_identity(701, &cancel), Some(owned.clone()));

        // Concurrent stop while Stopping must not double-signal.
        let reg1 = Arc::clone(&registry);
        let tok1 = cancel.clone();
        let task1 = tokio::spawn(async move { reg1.stop_processes(vec![701], &tok1).await });
        state.kill_started.notified().await;

        let calls_before = state.kill_calls.load(Ordering::SeqCst);
        let concurrent = registry.stop_processes(vec![701], &cancel).await;
        assert!(concurrent.stopped_process_ids.is_empty());
        assert_eq!(concurrent.remaining_process_ids, vec![701]);
        assert_eq!(state.kill_calls.load(Ordering::SeqCst), calls_before);

        state.release_wait.notify_one();
        let finished = task1.await.unwrap();
        assert_eq!(finished.stopped_process_ids, vec![701]);
        assert!(finished.remaining_process_ids.is_empty());
        assert!(registry.is_empty());
    }

    #[tokio::test]
    async fn registry_with_real_child_releases_exited_and_kills_live_no_window() {
        let registry = OwnedProcessRegistry::new();
        let cancel = CancellationToken::new();
        let exe = std::env::current_exe().unwrap().to_string_lossy().to_string();

        // 1. Live child killed via retained handle (stdout hits EOF once terminated & reaped).
        let mut live_child = spawn_hidden_self("tests::sleep_child_fixture", false);
        let mut live_stdout = live_child.stdout.take().expect("piped stdout");
        let live_pid = live_child.id().expect("live pid");
        let live_owned = registry
            .register(
                live_pid,
                mpt_adb_forwarder::time_util::now_unix_ms(),
                exe.clone(),
                Box::new(live_child),
            )
            .unwrap();
        assert_eq!(registry.get_process_identity(live_pid, &cancel), Some(live_owned));
        let stop_res = registry.stop_processes(vec![live_pid], &cancel).await;
        assert_eq!(stop_res.stopped_process_ids, vec![live_pid]);
        assert!(stop_res.remaining_process_ids.is_empty());
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), live_stdout.read_to_end(&mut buf))
            .await
            .expect("killed child stdout reached EOF promptly")
            .unwrap();
        assert!(registry.is_empty());

        // 2. Child that exits on its own has its retained handle released on next inspection.
        let mut exiting_child = spawn_hidden_self("tests::wait_for_stdin_fixture", true);
        let child_stdin = exiting_child.stdin.take().expect("piped stdin");
        let mut child_stdout = exiting_child.stdout.take().expect("piped stdout");
        let exiting_pid = exiting_child.id().expect("exiting pid");
        let _ = registry
            .register(
                exiting_pid,
                mpt_adb_forwarder::time_util::now_unix_ms(),
                exe,
                Box::new(exiting_child),
            )
            .unwrap();
        assert_eq!(registry.len(), 1);
        drop(child_stdin);
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), child_stdout.read_to_end(&mut out))
            .await
            .expect("exiting child stdout reached EOF promptly")
            .unwrap();
        // Wait briefly for OS exit status to become observable to try_wait.
        let mut released = false;
        for _ in 0..30 {
            if registry.get_process_identity(exiting_pid, &cancel).is_none() {
                released = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(released, "exited child handle should be released");
        assert!(registry.is_empty());
    }

    #[tokio::test]
    async fn system_runner_owns_only_launched_tunnels_and_reaps_on_cancel() {
        let runner = SystemProcessRunner;
        let cancel = CancellationToken::new();
        let exe = std::env::current_exe().unwrap();
        let exe_str = exe.to_string_lossy().to_string();
        let stem = exe
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap()
            .to_string();

        // Pre-cancelled start never spawns or registers anything.
        let pre_cancel = CancellationToken::new();
        pre_cancel.cancel();
        let pre_res = runner
            .start_long_running(
                LongRunningRequest {
                    program: exe_str.clone(),
                    args: vec![
                        "--exact".into(),
                        "tests::sleep_child_fixture".into(),
                        "--ignored".into(),
                    ],
                    startup_timeout: Duration::from_secs(1),
                },
                &pre_cancel,
            )
            .await;
        assert!(!pre_res.started);
        assert_eq!(pre_res.process_id, 0);
        assert!(pre_res.ownership.is_none());

        // Early-exiting child is not registered.
        let early_res = runner
            .start_long_running(
                LongRunningRequest {
                    program: exe_str.clone(),
                    args: vec!["--list".into()],
                    startup_timeout: Duration::from_secs(1),
                },
                &cancel,
            )
            .await;
        assert!(!early_res.started);
        assert_eq!(early_res.process_id, 0);
        assert!(early_res.ownership.is_none());

        // Live tunnel lifecycle: start -> identify -> find -> refuse untrusted PID -> stop.
        let started = runner
            .start_long_running(
                LongRunningRequest {
                    program: exe_str.clone(),
                    args: vec![
                        "--exact".into(),
                        "tests::sleep_child_fixture".into(),
                        "--ignored".into(),
                    ],
                    startup_timeout: Duration::from_millis(150),
                },
                &cancel,
            )
            .await;
        assert!(started.started, "{}", started.error);
        let owned = started.ownership.expect("ownership record");
        assert_eq!(owned.process_id, started.process_id);
        assert_eq!(owned.ownership_token.len(), 32);
        assert_eq!(owned.executable_path, exe_str);
        assert_eq!(
            runner.get_process_identity(owned.process_id, &cancel).await,
            Some(owned.clone())
        );
        assert!(
            runner
                .find_process_ids(stem.clone(), &cancel)
                .await
                .contains(&owned.process_id)
        );

        // Untrusted PIDs (including our own PID) are never claimed or signaled.
        let self_pid = std::process::id();
        assert!(runner.get_process_identity(self_pid, &cancel).await.is_none());
        let refuse = runner.stop_processes(vec![self_pid, u32::MAX, 0], &cancel).await;
        assert!(refuse.stopped_process_ids.is_empty());
        assert_eq!(refuse.remaining_process_ids, vec![self_pid, u32::MAX, 0]);

        let stopped = runner
            .stop_processes(vec![owned.process_id, self_pid], &cancel)
            .await;
        assert_eq!(stopped.stopped_process_ids, vec![owned.process_id]);
        assert_eq!(stopped.remaining_process_ids, vec![self_pid]);
        assert!(
            runner
                .get_process_identity(owned.process_id, &cancel)
                .await
                .is_none()
        );
        assert!(
            !runner
                .find_process_ids(stem, &cancel)
                .await
                .contains(&owned.process_id)
        );

        // Stopping an already-removed PID never signals anything.
        let second = runner.stop_processes(vec![owned.process_id], &cancel).await;
        assert!(second.stopped_process_ids.is_empty());
        assert_eq!(second.remaining_process_ids, vec![owned.process_id]);

        // Mid-startup cancellation kills & reaps without registering.
        let mid_cancel = CancellationToken::new();
        let trigger = mid_cancel.clone();
        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            trigger.cancel();
        });
        let cancelled_start = runner
            .start_long_running(
                LongRunningRequest {
                    program: exe_str.clone(),
                    args: vec![
                        "--exact".into(),
                        "tests::sleep_child_fixture".into(),
                        "--ignored".into(),
                    ],
                    startup_timeout: Duration::from_secs(1),
                },
                &mid_cancel,
            )
            .await;
        cancel_task.await.unwrap();
        assert!(!cancelled_start.started);
        assert_eq!(cancelled_start.process_id, 0);
        assert!(cancelled_start.ownership.is_none());

        // Short-lived `run` cancellation and timeout reap child cleanly.
        let run_cancel = CancellationToken::new();
        let run_trigger = run_cancel.clone();
        let run_cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            run_trigger.cancel();
        });
        let run_cancelled = tokio::time::timeout(
            Duration::from_secs(3),
            runner.run(
                ProcessRequest {
                    program: exe_str.clone(),
                    args: vec![
                        "--exact".into(),
                        "tests::sleep_child_fixture".into(),
                        "--ignored".into(),
                    ],
                    timeout: Duration::from_secs(10),
                    stdin: None,
                },
                &run_cancel,
            ),
        )
        .await
        .expect("cancelled run finished promptly");
        run_cancel_task.await.unwrap();
        assert!(!run_cancelled.success());
        assert!(!run_cancelled.timed_out);
        assert_eq!(run_cancelled.exit_code, -1);

        let run_timed_out = tokio::time::timeout(
            Duration::from_secs(3),
            runner.run(
                ProcessRequest {
                    program: exe_str,
                    args: vec![
                        "--exact".into(),
                        "tests::sleep_child_fixture".into(),
                        "--ignored".into(),
                    ],
                    timeout: Duration::from_millis(150),
                    stdin: None,
                },
                &cancel,
            ),
        )
        .await
        .expect("timed-out run finished promptly");
        assert!(!run_timed_out.success());
        assert!(run_timed_out.timed_out);
    }
}
