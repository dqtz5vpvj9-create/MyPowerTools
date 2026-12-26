use crate::{Message, Route, client::Client};
use anyhow::{Context as _, Result, ensure};
use cpui::{Context as FrameContext, Offscreen};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, time::Duration};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;

const TIMEOUT: Duration = Duration::from_secs(10);
const STACK_SIZE: usize = 8 * 1024 * 1024;

struct CancelOnDrop(CancellationToken);
impl Drop for CancelOnDrop {
    fn drop(&mut self) { self.0.cancel(); }
}

fn fresh_endpoint(temp: &Path, label: &str) -> String {
    #[cfg(windows)] {
        let _ = temp;
        format!("mpt-live-snapshot-{label}-{}", uuid::Uuid::new_v4().simple())
    }
    #[cfg(unix)] { temp.join(format!("{label}.sock")).to_string_lossy().into_owned() }
}

fn expected_services() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for tool in mpt_catalog::desktop_tools() {
        for unit_id in &tool.units {
            out.insert(unit_id.clone(), tool.title.clone());
        }
    }
    #[cfg(windows)]
    out.insert("ddns.service".to_owned(), "动态域名更新".to_owned());
    out
}

fn fetch_live_snapshot() -> Result<Value> {
    let temp = tempfile::tempdir().context("create temp data root")?;
    let (host, service) = (fresh_endpoint(temp.path(), "h"), fresh_endpoint(temp.path(), "s"));
    let endpoints = mpt_core::Endpoints { host, service };
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let core = mpt_core::Core::open(temp.path().to_path_buf()).context("open core")?;
    let cancel = core.cancellation();
    let _stop = CancelOnDrop(cancel.clone());
    let (server_core, server_ep) = (core.clone(), endpoints.clone());
    let server = rt.spawn(async move { server_core.serve(server_ep).await });
    let outcome = rt.block_on(async {
        let result = async {
            let deadline = Instant::now() + TIMEOUT;
            let client = loop {
                match Client::open_at(temp.path(), &endpoints.host, &endpoints.service).await {
                    Ok(c) => break c,
                    Err(e) => {
                        ensure!(!server.is_finished(), "core exited early: {e:#}");
                        ensure!(Instant::now() < deadline, "connect timed out: {e:#}");
                        sleep(Duration::from_millis(25)).await;
                    }
                }
            };
            let (_, snap) = timeout(TIMEOUT, client.snapshot(true)).await??;
            Ok::<_, anyhow::Error>(snap)
        }
        .await;
        cancel.cancel();
        let served = timeout(TIMEOUT, server).await??;
        match (result, served) {
            (Ok(snap), Ok(())) => Ok(snap),
            (Err(err), Ok(())) => Err(err),
            (Ok(_), Err(err)) => Err(err).context("core serve failed"),
            (Err(err), Err(s)) => Err(s).context(format!("core serve failed ({err:#})")),
        }
    });
    drop(core);
    rt.shutdown_timeout(Duration::from_secs(2));
    temp.close().context("cleanup temp data root")?;
    outcome
}

fn all_texts(ctx: &FrameContext) -> Vec<String> {
    ctx.accessibility()
        .nodes
        .into_iter()
        .flat_map(|(_, n)| [n.label().map(str::to_owned), n.value().map(str::to_owned)])
        .flatten()
        .filter(|s| !s.is_empty())
        .collect()
}

#[test]
fn core_snapshot_reaches_cpui_services() {
    let expected = expected_services();
    assert!(!expected.is_empty(), "catalog declares no service units");
    let snapshot = fetch_live_snapshot().expect("fetch live core snapshot");
    assert_eq!(snapshot["connected"], true);
    let services = snapshot["services"].as_array().expect("services array");
    assert!(!services.is_empty(), "core snapshot returned no services");
    let mut actual = BTreeMap::new();
    for svc in services {
        let id = svc["id"].as_str().expect("service id").to_owned();
        let title = svc["title"].as_str().expect("service title").to_owned();
        assert!(!id.is_empty() && !title.is_empty(), "empty service: {svc}");
        assert_eq!(svc["state"], "inactive", "unit started: {svc}");
        assert_eq!(svc["autostart"], false, "unexpected autostart: {svc}");
        assert_eq!(svc["executionMode"], "embedded", "bad mode: {svc}");
        assert_eq!(svc["pid"], 0, "embedded unit pid != 0: {svc}");
        assert!(actual.insert(id, title).is_none(), "duplicate unit: {svc}");
    }
    assert_eq!(actual, expected);

    std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(move || {
            let (mut app, mut queue) = super::tests::app();
            assert_eq!(app.data["services"], json!([]));
            let mut theme = mpt_workspace::light_theme();
            theme.motion = 0.0;
            let mut ctx = FrameContext::new(theme);
            let mut target = Offscreen::new(1180.0, 760.0, 1.0).unwrap();
            app.navigate(Route::new("services", ""));
            for _ in 0..2 { ctx.frame(&mut target, &mut app); }
            assert!(all_texts(&ctx).iter().any(|t| t.contains("暂无已注册后台服务")));
            app.receive(Message::Snapshot(snapshot));
            for _ in 0..2 { ctx.frame(&mut target, &mut app); }
            assert!(queue.try_recv().is_err());
            let texts = all_texts(&ctx);
            let badge = format!("显示 {} / {}", expected.len(), expected.len());
            assert!(!texts.iter().any(|t| t.contains("暂无已注册后台服务")));
            assert!(texts.iter().any(|t| t == &badge), "missing {badge:?}");
            for (id, title) in &expected {
                assert!(texts.iter().any(|t| t == title), "missing title {title:?}");
                assert!(texts.iter().any(|t| t == id), "missing id {id:?}");
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
