//! Native shell operations behind the authenticated HostControl command channel.
use crate::{Core,time};
use anyhow::{Context,Result,bail,ensure};
use mpt_protocol::host::*;
use mpt_storage::{ShortcutDefinitionRef,ShortcutEdit,Store,atomic_write_bytes};
use serde_json::{Value,json};
use std::{fs,path::{Path,PathBuf}};
use tonic::Status;

const PALETTE:&str="desktop.palette";
const SHOW:&str="desktop.show";

pub(crate) fn shortcuts(store:&Store)->mpt_storage::Result<Value>{
    let config=store.read_shortcuts()?;
    let mut entries=vec![
        json!({"id":PALETTE,"title":"命令面板","scope":"global","bindings":[{"gesture":"Alt+Space","platform":"windows"},{"gesture":"Cmd+Shift+Space","platform":"macos"}]}),
        json!({"id":SHOW,"title":"打开工作台","scope":"global","bindings":[]}),
    ];
    for tool in mpt_catalog::desktop_tools(){
        // System bindings are declared on the module, page bindings on the UI.
        for hotkey in tool.hotkeys.as_array().into_iter().flatten(){
            let (Some(key),Some(cmd))=(hotkey["id"].as_str(),hotkey["commandId"].as_str()) else {continue};
            let Some(def)=tool.commands.iter().find(|c|c["id"]==cmd) else {continue};
            let gesture=hotkey["default"].as_str().unwrap_or_default();
            let defaults=if gesture.is_empty(){json!([])}else{json!([{"gesture":gesture,"platform":"all"}])};
            entries.push(json!({
                "id":mpt_storage::legacy_shortcut_id(&tool.module,key),
                "title":def["title"].as_str().unwrap_or(cmd),
                "toolId":tool.id, "commandId":cmd, "scope":"global",
                "legacyModuleId":tool.module,"legacyHotkeyId":key,
                "description":hotkey["reason"], "bindings":defaults,
                "disabled":hotkey["enabledByDefault"]==false
            }));
        }
        for entry in tool.shortcuts.as_array().into_iter().flatten(){
            let mut row=entry.clone();
            row["toolId"]=json!(tool.id);
            if !row["scope"].is_string(){row["scope"]=json!("tool");}
            entries.push(row);
        }
    }
    for row in &mut entries{
        row["defaults"]=row["bindings"].clone();
        if let Some(change)=config.overrides.iter().find(|item|item.id.eq_ignore_ascii_case(row["id"].as_str().unwrap_or(""))){
            // The storage wire format uses PascalCase. Keep desktop payloads camelCase.
            row["bindings"]=Value::Array(change.bindings.iter().map(|b|json!({"gesture":b.gesture,"platform":b.platform})).collect());
            row["disabled"]=json!(change.disabled);
            row["isUser"]=json!(true);
        }
        let gesture=row["bindings"].as_array().into_iter().flatten().find(|b|{
            b["platform"].is_null()||b["platform"]=="all"||b["platform"]==std::env::consts::OS
        }).and_then(|b|b["gesture"].as_str()).unwrap_or_default().to_owned();
        row["gesture"]=json!(gesture);
    }
    Ok(json!({"revision":config.revision,"shortcuts":entries}))
}
pub(crate) fn preferences(store:&Store)->mpt_storage::Result<Value>{
    let p=store.tool_preferences_snapshot();
    let mut out=shortcuts(store)?;
    out["favorites"]=json!(p.favorite_tool_ids);
    out["recent"]=json!(p.recent_tool_ids);
    out["theme"]=json!(store.theme());
    out["uiScale"]=json!(store.ui_scale());
    #[cfg(windows)]
    let memory=mpt_windows::process_private_bytes(std::process::id());
    #[cfg(target_os="macos")]
    let memory=mpt_macos::process_private_bytes(std::process::id());
    #[cfg(not(any(windows,target_os="macos")))]
    let memory:Option<u64>=None;
    if let Some(bytes)=memory{out["coreMiB"]=json!(bytes as f64/1048576.0);}
    out["corePid"]=json!(std::process::id());
    out["labels"]=json!(store.list_labels());
    Ok(out)
}

impl Core{
    pub(crate) async fn desktop_command(&self,cmd:&str,args:Value)->Result<Value>{
        match cmd{
            "desktop.preferences"=>return Ok(self.disk(preferences).await?),
            "desktop.favorite"|"desktop.opened"=>{
                let id=self.catalog.read().tool(args["id"].as_str().unwrap_or_default())?.id.clone();
                let favorite=if cmd=="desktop.favorite"{Some(args["favorite"].as_bool().context("missing favorite state")?)}else{None};
                self.disk(move|s|match favorite{Some(favorite)=>s.set_favorite_tool(&id,favorite),None=>s.record_tool_opened(&id)}).await?;
            },
            "desktop.theme"=>{
                let theme=args["theme"].as_str().context("missing theme")?.to_owned();
                ensure!(matches!(theme.as_str(),"dark"|"light"|"system"),"invalid theme");
                self.disk(move|s|s.set_theme(&theme)).await?;
            }
            "desktop.ui-scale"=>{
                let scale=args["uiScale"].as_str().context("missing uiScale")?.to_owned();
                ensure!(matches!(scale.as_str(),"compact"|"standard"|"comfortable"|"large"),"invalid uiScale");
                self.disk(move|s|s.set_ui_scale(&scale)).await?;
            }
            "desktop.shortcuts.apply"=>{
                let revision=args["revision"].as_u64().context("missing shortcut revision")?;
                let mut edits=args["edits"].as_array().cloned().context("missing edits")?;
                for edit in &mut edits{
                    if edit["bindings"].is_null(){
                        edit["bindings"]=match edit["gesture"].as_str(){
                            Some(g) if !g.is_empty()=>json!([{"gesture":g,"platform":std::env::consts::OS}]),
                            _=>json!([])
                        };
                    }
                }
                let edits:Vec<ShortcutEdit>=serde_json::from_value(Value::Array(edits))?;
                self.disk(move|store|{
                    let defs=shortcuts(store)?["shortcuts"].as_array().into_iter().flatten()
                        .filter_map(|row|row["id"].as_str().map(|id|ShortcutDefinitionRef{
                            id:id.into(),
                            legacy_module_id:row["legacyModuleId"].as_str().unwrap_or_default().to_owned(),
                            legacy_hotkey_id:row["legacyHotkeyId"].as_str().unwrap_or_default().to_owned()
                        })).collect::<Vec<_>>();
                    store.update_shortcuts(revision,&edits,&defs)
                }).await?;
                self.bindings_changed.notify_one();
            }
            "desktop.notifications.clear"=>{
                let cleared=self.store.notifications().clear();
                self.events.publish("runner","notification.cleared",json!({"count":cleared}));
                return Ok(json!({"count":cleared}));
            }
            "desktop.notifications.read-all"=>{
                self.disk(|s|{
                    let ids:Vec<_>=s.notifications().list().into_iter().filter(|r|!r.is_read).map(|r|r.id).collect();
                    for id in ids{s.set_notification_read_state(&id,true)?;}
                    Ok(())
                }).await?;
                self.events.publish("runner","notification.readStateChanged",json!({"all":true}));
                return Ok(json!({"ok":true}));
            }
            "desktop.autostart"=>{
                let id=args["id"].as_str().context("missing unit id")?.to_string();
                let enabled=args["enabled"].as_bool().context("missing enabled flag")?;
                let _gate=self.mutations.lock().await;
                self.supervisor.snapshot(&id)?;
                let key=id.clone();
                self.disk(move|s|{
                    let config=s.get_settings("desktop")?;
                    let mut units=config.values.get("autostart").and_then(Value::as_object).cloned().unwrap_or_default();
                    units.insert(key,json!(enabled));
                    let mut patch=serde_json::Map::new();
                    patch.insert("autostart".into(),Value::Object(units));
                    s.update_settings(mpt_storage::SettingsPatch::new("desktop",config.revision,patch))
                }).await?;
                self.supervisor.set_autostart(&id,enabled,None).await?;
                self.events.publish("runner","service.changed",json!({"unitId":id,"autostart":enabled}));
                return Ok(json!({"ok":true}));
            }
            _=>bail!("unrecognized desktop command"),
        }
        self.events.publish("runner","desktop.preferences.changed",json!({"command":cmd}));
        Ok(self.disk(preferences).await?)
    }

    pub(crate) async fn audit(&self,q:ListBrokerAuditRequest)->Result<ListBrokerAuditResponse,Status>{
        let mut roots=vec![self.root.as_ref().clone()];
        if let Ok(exe)=std::env::current_exe(){if let Some(path)=exe.parent(){roots.push(path.to_owned());}}
        #[cfg(windows)]
        if let Some(programs)=std::env::var_os("ProgramFiles"){roots.push(PathBuf::from(programs).join("MyPowerTools/Broker"));}
        let limit=if q.limit==0{50}else{q.limit.min(200) as usize};
        let entries=self.disk(move|s|{
            let mut entries=vec![];
            for root in roots{
                let path=root.join("Audit/broker-audit.jsonl");
                if !path.is_file(){continue}
                for line in s.tail_lines(&path,4096)?{
                    let Ok(v)=serde_json::from_str::<Value>(&line) else{continue};
                    let get=|key:&str|v[key].as_str().unwrap_or_default().to_owned();
                    if !q.module_id.is_empty()&&q.module_id!=get("ModuleId")||!q.action_id.is_empty()&&q.action_id!=get("ActionId"){continue;}
                    entries.push(BrokerAuditEntry{audit_id:get("AuditId"),time:time(&get("Time")),module_id:get("ModuleId"),action_id:get("ActionId"),
                        permission_level:get("PermissionLevel"),scope:get("Scope"),reason:get("Reason"),
                        requires_broker:v["RequiresBroker"]==true,result:get("Result"),rollback:get("Rollback")});
                }
            }
            entries.sort_by_key(|e|std::cmp::Reverse(e.time.map(|v|(v.seconds,v.nanos))));
            let mut seen=std::collections::HashSet::new();
            entries.retain(|e|seen.insert(e.audit_id.clone()));
            entries.truncate(limit);
            Ok(entries)
        }).await?;
        Ok(ListBrokerAuditResponse{entries})
    }

    pub(crate) async fn package(&self,op:&'static str,input:String)->Result<PackageOperationResult,Status>{
        let _gate=self.mutations.lock().await;
        let root=self.root.clone();
        let outcome=tokio::task::spawn_blocking(move||panel_operation(&root,op,&input)).await
            .map_err(|_|Status::internal("package task failed"))?;
        let mut result=PackageOperationResult{operation:op.into(),..Default::default()};
        match outcome{
            Ok((id,path))=>{
                self.refresh_panels().await?;
                result.success=true;
                result.package_id=id;
                result.target_path=path.display().to_string();
            }
            Err(err)=>result.message=err.to_string(),
        }
        let c=self.catalog.read();
        result.package_count=c.packages(true).len() as u32;
        result.module_count=c.tools.len() as u32;
        Ok(result)
    }
}

/// Built-in tools have a single version and trust boundary with the desktop.
/// The only executable-free package that can be installed independently is a web shortcut.
fn panel_operation(root:&Path,op:&str,input:&str)->Result<(String,PathBuf)>{
    let id=if op=="install"{
        Path::new(input).file_name().and_then(|p|p.to_str()).and_then(|p|p.strip_suffix(".mpt.json"))
            .context("请选择 .mpt.json 网页快捷方式")?
    }else{input.strip_prefix("custom.").context("内置工具随桌面应用更新，可在模块设置中单独停用")?};
    ensure!(mpt_catalog::safe_id(id)&&id.len()<=116,"invalid shortcut id");
    let name=format!("{id}.mpt.json");
    let target=root.join("custom-tools").join(&name);
    let backup=root.join("state/panel-backups").join(name);
    let read=|p:&Path|->Result<Vec<u8>>{
        let meta=fs::symlink_metadata(p)?;
        ensure!(meta.is_file()&&meta.len()<65536,"invalid panel file");
        let body=fs::read(p)?;
        let v:Value=serde_json::from_str(std::str::from_utf8(&body)?.trim_start_matches('\u{feff}'))?;
        mpt_catalog::web_url(v["url"].as_str().context("url")?)?;
        ensure!(v["title"].as_str().is_some_and(|v|!v.trim().is_empty()&&v.len()<=512),"invalid title");
        Ok(body)
    };
    match op{
        "install"=>{
            let body=read(Path::new(input))?;
            if target.exists(){atomic_write_bytes(&backup,&read(&target)?)?;}
            atomic_write_bytes(&target,&body)?;
        }
        "uninstall"=>{atomic_write_bytes(&backup,&read(&target)?)?;fs::remove_file(&target)?;}
        "rollback"=>atomic_write_bytes(&target,&read(&backup)?)?,
        "repair"=>{if read(&target).is_err(){atomic_write_bytes(&target,&read(&backup)?)?;}},
        _=>bail!("unknown package operation")
    }
    Ok((format!("custom.{id}"),target))
}
