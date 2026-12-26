//! Attach listeners only on first use. Opening the shell or listing installed
//! tools must not create an input statistics database or a notification inbox.
use crate::Core;
use parking_lot::Mutex;
use std::{collections::HashMap, sync::Arc};
use tokio::task::JoinHandle;

pub(super) type Bridges = Arc<Mutex<HashMap<String,JoinHandle<()>>>>;

impl Core {
    pub(super) fn watch_tool(&self, id: &str) {
        if !matches!(id, "remote-notifications" | "input-monitor") || self.shutdown.is_cancelled() {
            return
        }
        let Some(tool) = mpt_catalog::find(id) else { return };
        let mut active = self.bridges.lock();
        if active.get(id).is_some_and(|task| !task.is_finished()) || !self.catalog.read().enabled(tool) {
            return
        }
        let task = match id {
            "remote-notifications" => tokio::spawn(crate::notification_events::forward(self.clone())),
            #[cfg(windows)]
            "input-monitor" => tokio::spawn(crate::input_events::forward(self.clone())),
            _ => return,
        };
        active.insert(id.to_string(), task);
    }

    pub(super) fn unwatch_tool(&self, id: &str) {
        if let Some(task) = self.bridges.lock().remove(id) {
            task.abort();
        }
    }

    pub(super) async fn finish_bridges(&self) {
        let pending = std::mem::take(&mut *self.bridges.lock());
        for (_, task) in pending {
            let _ = task.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn listeners_are_lazy_singleton_and_detach_on_disable() {
        let tmp = tempfile::tempdir().unwrap();
        let core = Core::open(tmp.path().to_owned()).unwrap();
        core.watch_tool("unrelated");
        assert!(core.bridges.lock().is_empty());
        assert!(!tmp.path().join("state/tools/input-monitor").exists());
        core.watch_tool("remote-notifications");
        let first = core.bridges.lock()["remote-notifications"].id();
        core.watch_tool("remote-notifications");
        assert_eq!(first,core.bridges.lock()["remote-notifications"].id());
        core.unwatch_tool("remote-notifications");
        assert!(core.bridges.lock().is_empty());
        core.shutdown.cancel();
        core.watch_tool("remote-notifications");
        assert!(core.bridges.lock().is_empty());
        core.finish_bridges().await;
    }
}
