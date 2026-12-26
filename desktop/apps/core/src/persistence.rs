//! Synchronous disk work stays off the Tokio reactor and off the desktop thread.
use crate::{Core,time};
use mpt_protocol::{host::*,json_to_struct,struct_to_json};
use mpt_storage::{Store,StorageError,SettingsPatch,SettingsSnapshotDocument};
use serde_json::{Value,json};
use tonic::Status;

pub(crate) fn err(e:StorageError)->Status{
    let text=e.to_string();
    match e.error_code(){
        Some("MPT_SETTINGS_CONFLICT")=>Status::aborted(text),
        Some("MPT_VALIDATION_FAILED")=>Status::invalid_argument(text),
        Some("MPT_NOT_FOUND")=>Status::not_found(text),
        _=>Status::internal(text)
    }
}
fn settings(s:SettingsSnapshotDocument)->SettingsSnapshot{
    SettingsSnapshot{module_id:s.module_id,revision:s.revision,values:Some(json_to_struct(&Value::Object(s.values))),
        updated_at:time(&s.updated_at),apply_state:"applied".into(),apply_message:String::new()}
}
pub(crate) fn note(n:mpt_storage::NotificationRecord)->NotificationItem{
    NotificationItem{id:n.id,time:time(&n.time),module_id:n.module_id,level:n.level,title:n.title,body:n.body,
        is_read:n.is_read,is_truncated:n.is_truncated,original_bytes:n.original_bytes,retained_bytes:n.retained_bytes}
}
pub(crate) fn stats(s:mpt_storage::HistoryBufferStats)->HistoryBufferStats{
    HistoryBufferStats{retained_count:s.count as u32,retained_bytes:s.retained_bytes,max_entries:s.max_entries as u32,
        max_bytes:s.max_bytes,max_record_bytes:s.max_record_bytes as u32,added_count:s.added_count,evicted_count:s.evicted_count,
        truncated_count:s.truncated_count,truncated_bytes:s.truncated_bytes,rejected_count:s.rejected_count,unread_count:s.unread_count as u32,
        evicted_unread_count:s.evicted_unread_count,last_evicted_record_time:s.last_evicted_at.as_deref().and_then(time),
        last_evicted_unread_record_time:s.last_evicted_unread_at.as_deref().and_then(time),unretained_completion_count:s.unretained_completion_count}
}
pub(crate) fn stamp(t:prost_types::Timestamp)->Result<String,Status>{
    if !(0..1_000_000_000).contains(&t.nanos){return Err(Status::invalid_argument("invalid timestamp"))}
    chrono::DateTime::from_timestamp(t.seconds,t.nanos as u32)
        .map(|v|v.to_rfc3339_opts(chrono::SecondsFormat::Nanos,true)).ok_or_else(||Status::invalid_argument("invalid timestamp"))
}

impl Core{
    pub(crate) async fn disk<T:Send+'static>(&self,f:impl FnOnce(&Store)->Result<T,StorageError>+Send+'static)->Result<T,Status>{
        let store=self.store.clone();
        tokio::task::spawn_blocking(move||f(&store)).await.map_err(|_|Status::internal("storage task failed"))?.map_err(err)
    }
    pub(crate) fn settings_key(&self,id:&str)->Result<String,Status>{
        if matches!(id,"runner"|"runner.shortcuts"|"ddns"|"desktop"){return Ok(id.into())}
        self.catalog.read().tool(id).map(|t|t.module.clone())
    }
    pub(crate) async fn read_settings(&self,id:&str)->Result<SettingsSnapshot,Status>{
        let key=self.settings_key(id)?;
        self.disk(move|s|s.get_settings(&key)).await.map(settings)
    }
    pub(crate) async fn patch_settings(&self,q:UpdateSettingsRequest)->Result<SettingsSnapshot,Status>{
        let key=self.settings_key(&q.module_id)?;
        let Value::Object(patch)=q.patch.as_ref().map(struct_to_json).unwrap_or_else(||json!({}))else{
            return Err(Status::invalid_argument("settings patch must be an object"))
        };
        let req=SettingsPatch::new(key.clone(),q.expected_revision,patch);
        let next=self.disk(move|s|s.update_settings(req)).await?;
        self.events.publish(&key,"settings.updated",json!({"revision":next.revision}));
        Ok(settings(next))
    }
    pub(crate) fn list_notes(&self,q:ListNotificationsRequest)->Result<ListNotificationsResponse,Status>{
        let center=self.store.notifications();
        let since=q.since.map(stamp).transpose()?;
        let until=q.until.map(stamp).transpose()?;
        let rows=center.query(mpt_storage::NotificationQuery{
            module_id:(!q.module_id.is_empty()).then_some(q.module_id.as_str()),
            level:(!q.level.is_empty()).then_some(q.level.as_str()),since:since.as_deref(),until:until.as_deref(),
            is_read:None,limit:None,
        });
        let total_count=rows.len() as u32;
        let unread_count=rows.iter().filter(|n|!n.is_read).count() as u32;
        let limit=if q.limit==0{50}else{q.limit.min(500)};
        let notifications=rows.into_iter().filter(|r|match q.read_filter{1=>r.is_read,2=>!r.is_read,_=>true})
            .take(limit as usize).map(note).collect();
        Ok(ListNotificationsResponse{notifications,total_count,unread_count,history_buffer:Some(stats(center.stats()))})
    }
    pub(crate) async fn set_read(&self,q:SetNotificationReadStateRequest)->Result<SetNotificationReadStateResponse,Status>{
        let _gate=self.mutations.lock().await;
        let mut n=self.store.notifications().list().into_iter().find(|n|n.id==q.notification_id)
            .ok_or_else(||Status::not_found("notification not found"))?;
        let changed=n.is_read!=q.is_read;
        if changed{
            self.disk(move|s|s.set_notification_read_state(&q.notification_id,q.is_read)).await?;
            n.is_read=q.is_read;
            self.events.publish(&n.module_id,"notification.readStateChanged",json!({"id":n.id,"isRead":n.is_read}));
        }
        Ok(SetNotificationReadStateResponse{notification:Some(note(n)),changed})
    }
    pub(crate) async fn module_state(&self,q:SetModuleEnabledRequest)->Result<ModuleDetail,Status>{
        let _gate=self.mutations.lock().await;
        let tool=self.catalog.read().tool(&q.module_id)?;
        let key=tool.module.clone();
        self.disk(move|s|s.set_module_enabled(&key,q.enabled)).await?;
        {
            let mut catalog=self.catalog.write();
            if q.enabled{catalog.disabled.remove(&tool.module);}else{catalog.disabled.insert(tool.module.clone());}
        }
        self.bindings_changed.notify_one();
        if !q.enabled{self.commands.cancel_module(&tool.module);}
        for unit in self.supervisor.list().into_iter().filter(|u|u.tool_id==tool.id){
            self.supervisor.set_enabled(&unit.unit_id,q.enabled,None).await.map_err(crate::units::failure)?;
            if q.enabled && unit.autostart{self.supervisor.start(&unit.unit_id).await.map_err(crate::units::failure)?;}
        }
        if !q.enabled{self.unwatch_tool(&tool.id);}
        self.events.publish(&tool.module,if q.enabled{"module.enabled"}else{"module.disabled"},json!({"toolId":tool.id,"enabled":q.enabled}));
        Ok(self.catalog.read().detail(&tool))
    }
}
