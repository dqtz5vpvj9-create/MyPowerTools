use crate::{Core,Endpoints};
use anyhow::{Context,Result};

impl Core{
    pub fn tray_action(&self,action:&str){
        let result=match action{
            "quit"=>{self.shutdown.cancel();return},
            "close-shell-only"=>{self.events.publish("runner","desktop.close",serde_json::json!({}));return},
            "palette"|"desktop.palette"=>self.activate("palette","",""),
            "controls"=>self.activate("system","",""),
            "show"|"desktop.show"=>self.activate("home","",""),
            _=>{
                self.events.publish("runner","desktop.shortcut",serde_json::json!({"id":action}));
                return
            }
        };
        if let Err(err)=result{self.logs.log("runner","error",&err.to_string());}
    }

    #[cfg(windows)]
    pub(crate) fn native_windows(&self)->Result<WindowsDesktop>{
        let shell=self.clone();
        let tray=mpt_windows::start_tray(move|event|shell.tray_action(&event))?;
        let core=self.clone();
        let handle = tokio::runtime::Handle::current();
        let hotkeys=mpt_windows::GlobalHotkeyService::start(move|event|core.handle_native_hotkey(&event.action,&handle))?;
        let host=self.clone();
        let task=tokio::spawn(async move{
            let hotkeys=std::sync::Arc::new(hotkeys);
            loop{
                let keys=hotkeys.clone();
                let core=host.clone();
                let _=tokio::task::spawn_blocking(move||{
                    let config=match crate::desktop::shortcuts(&core.store){
                        Ok(config)=>config,Err(e)=>{core.logs.log("runner","error",&e.to_string());return}
                    };
                    let bindings=config["shortcuts"].as_array().into_iter().flatten().filter_map(|v|{
                        if v["disabled"]==true||v["scope"]!="global"{return None;}
                        if let Some(id)=v["toolId"].as_str() {
                            let t=mpt_catalog::find(id)?;
                            if !core.catalog.read().enabled(t){return None;}
                        }
                        if (std::env::var("MPT_DISABLE_GLOBAL_HOTKEYS").as_deref() == Ok("1")
                            || std::env::var("MPT_SKIP_DEV_HOTKEYS").as_deref() == Ok("1"))
                            && v["isUser"] != true
                        {
                            return None;
                        }
                        let id=v["id"].as_str()?;
                        let gesture=v["gesture"].as_str()?.trim();
                        if gesture.is_empty(){return None;}
                        Some(mpt_windows::HotkeyBinding::new(id,gesture,"global",v["title"].as_str().unwrap_or(id)).with_action(id))
                    }).collect::<Vec<_>>();
                    match keys.sync_bindings(&bindings){
                        Ok(rows)=>*core.hotkeys.write()=rows.into_iter().map(|r|mpt_protocol::host::RuntimeHotkeyDiagnostics{
                            command_id:r.id.clone(),id:r.id,scope:"global".into(),gesture:r.active_gesture.unwrap_or(r.requested_gesture),
                            state:format!("{:?}",r.state),message:r.message,..Default::default()
                        }).collect(),
                        Err(e)=>{core.logs.log("runner","error",&e.to_string());}
                    }
                }).await;
                tokio::select!{_=host.shutdown.cancelled()=>break,_=host.bindings_changed.notified()=>{}}
            }
        });
        Ok(WindowsDesktop{_tray:tray,bindings:task})
    }

    /// Run the macOS status item on its main thread. On Windows the notification
    /// area and global hotkeys use dedicated sleeping message loops.
    pub fn run(mut self,addr:Endpoints,native:bool)->Result<()>{
        self.native=native;
        #[cfg(target_os="macos")]
        if native{
            let tray=self.clone();
            let (_,out)=mpt_macos::run_tray_with_tokio(mpt_macos::TrayOptions::default(),
                move|event|tray.tray_action(&event),move|_handle,mut stop|async move{
                    let shutdown=self.shutdown.clone();
                    tokio::spawn(async move{let _=stop.changed().await;shutdown.cancel();});
                    self.serve(addr).await
                }).map_err(|e|anyhow::anyhow!("{e}"))?;
            return out.context("unable to start macOS runtime")?
        }
        let runtime=tokio::runtime::Builder::new_multi_thread().worker_threads(2)
            .thread_name("mpt-core").enable_all().build().context("start Tokio")?;
        let result=runtime.block_on(async move{
            let shutdown=self.shutdown.clone();
            tokio::spawn(async move{if tokio::signal::ctrl_c().await.is_ok(){shutdown.cancel()}});
            self.serve(addr).await
        });
        runtime.shutdown_timeout(std::time::Duration::from_secs(3));
        result
    }
}
#[cfg(windows)]
pub(crate) struct WindowsDesktop{
    _tray:mpt_windows::Tray,
    bindings:tokio::task::JoinHandle<()>,
}
#[cfg(windows)]
impl Drop for WindowsDesktop{
    fn drop(&mut self){self.bindings.abort();}
}
