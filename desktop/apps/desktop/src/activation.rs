use crate::{Bus,Message};
use anyhow::{Context,Result,bail,ensure};
use clap::Parser;
use serde::{Deserialize,Serialize};
use std::{path::{Path,PathBuf},fs::File,time::Duration};

#[derive(Parser,Debug)]
#[command(version,about="MyPowerTools 桌面工作台")]
pub struct Options{
    #[arg(long)] pub data_root:Option<PathBuf>,
    #[arg(long,default_value="home")] surface:String,
    #[arg(long,alias="tool-id")] tool:Option<String>,
    #[arg(long,alias="route-id")] route:Option<String>,
    #[arg(long)] surface_activation:Option<String>,
    #[arg(long)] palette:bool,
    #[arg(value_name="mypowertools://…")] uri:Option<String>,
}

#[derive(Clone,Debug,Default,Serialize,Deserialize)]
pub struct Route{
    pub id:String,
    #[serde(default)] pub page:String,
    #[serde(default)] pub uri:String
}

impl Route{
    pub fn new(id:&str,page:&str)->Self{
        let id=match id{""|"shell"|"workspace"|"main"=>"home","controls"=>"system","commands"=>"palette",other=>other};
        let tool=mpt_catalog::find(id);
        let id=tool.map_or(id,|t|t.id.as_str()).to_owned();
        let page=if page.is_empty(){tool.map_or("",|t|t.primary.as_str())}else{page};
        Self{id,page:page.to_owned(),uri:String::new()}
    }
    pub fn valid(&self)->bool{
        mpt_catalog::safe_id(&self.id)&&(self.page.is_empty()||mpt_catalog::safe_id(&self.page))&&self.uri.len()<=16384
    }
    pub fn from_event(v:&serde_json::Value)->Self{
        Self::new(v["id"].as_str().or_else(||v["toolId"].as_str()).or_else(||v["surface"].as_str()).unwrap_or("home"),
            v["route"].as_str().or_else(||v["routeId"].as_str()).unwrap_or_default())
    }
    #[cfg(windows)]
    fn request(t:mpt_windows::activation::ToolActivationRequest)->Self{
        let mut route=Self::new(&t.tool_id,&t.route_id);
        if t.activation_uri!="mypowertools://show"{route.uri=t.activation_uri;}
        route
    }
}
impl Options {
    pub fn route(&self)->Result<Route>{
        if self.palette{return Ok(Route::new("palette",""))}
        if self.uri.is_some()||self.surface_activation.is_some(){
            #[cfg(windows)]{
                let activation=self.surface_activation.as_deref().and_then(mpt_windows::activation::deserialize_tool_activation)
                    .or_else(||self.uri.as_deref().and_then(mpt_windows::activation::parse_product_activation_uri));
                return activation.map(Route::request).context("无效的 MyPowerTools 链接");
            }
            #[cfg(not(windows))]{
                let payload=if let Some(raw)=&self.surface_activation{raw.clone()}else{
                    let url=url::Url::parse(self.uri.as_deref().unwrap_or_default())?;
                    ensure!(url.scheme()=="mypowertools"&&url.host_str()==Some("activate"),"无效的应用链接");
                    url.query_pairs().find(|(k,_)|k=="payload").context("缺少链接参数")?.1.into_owned()
                };
                let node:serde_json::Value=serde_json::from_str(&payload)?;
                let mut route=Route::new(node["ToolId"].as_str().context("缺少工具")?,node["RouteId"].as_str().unwrap_or_default());
                route.uri=node["ActivationUri"].as_str().unwrap_or_default().into();
                ensure!(route.valid()&&url::Url::parse(&route.uri).is_ok(),"无效的工具链接");
                return Ok(route)
            }
        }
        let route=Route::new(self.tool.as_deref().unwrap_or(&self.surface),self.route.as_deref().unwrap_or_default());
        ensure!(route.valid(),"无效的桌面入口");
        Ok(route)
    }
}

pub struct Instance{
    #[cfg(windows)] _pipe:mpt_windows::activation::ShellActivationServer,
    #[cfg(unix)] socket:PathBuf,
    _lock:File,
}

#[cfg(unix)]
impl Drop for Instance {
    fn drop(&mut self){let _=std::fs::remove_file(&self.socket);}
}

impl Instance {
    pub fn acquire(root:&Path,route:&Route,bus:Bus)->Result<Option<Self>>{
        let state=root.join("state");
        std::fs::create_dir_all(&state)?;
        let lock=File::options().create(true).truncate(false).read(true).write(true).open(state.join("rust-desktop.lock"))?;
        let primary=match fs2::FileExt::try_lock_exclusive(&lock){
            Ok(())=>true,
            Err(e) if e.kind()==std::io::ErrorKind::WouldBlock||e.raw_os_error()==Some(33)=>false,
            Err(e)=>return Err(e.into()),
        };
        #[cfg(windows)] {
            use mpt_windows::activation as win;
            let pipe=std::env::var("MPT_SHELL_PIPE").unwrap_or_else(|_|{
                if dirs::data_local_dir().is_some_and(|p|p.join("MyPowerTools")==root){
                    win::SHELL_ACTIVATION_PIPE_NAME.to_string()
                }else{
                    use std::hash::{DefaultHasher,Hash,Hasher};
                    let mut key=DefaultHasher::new();
                    root.to_string_lossy().to_lowercase().hash(&mut key);
                    format!("MyPowerTools.CPUI.{:016x}",key.finish())
                }
            });
            if !primary{
                let req=win::ShellActivationRequest::for_tool(win::ToolActivationRequest{
                    tool_id:route.id.clone(),route_id:route.page.clone(),
                    activation_uri:if route.uri.is_empty(){"mypowertools://show".into()}else{route.uri.clone()},
                    suppress_shell_window:false,
                });
                for _ in 0..10{
                    if win::try_forward_activation(&req,Duration::from_millis(250),Some(&pipe)){return Ok(None)}
                    std::thread::sleep(Duration::from_millis(35));
                }
                bail!("现有窗口未响应")
            }
            let server=win::ShellActivationServer::start(Some(&pipe),move|request|{
                if request.shutdown_shell{bus.send(Message::Close)}
                else if let Some(t)=request.tool_activation{
                    let route=Route::request(t);
                    if route.valid(){bus.send(Message::Activate(route))}
                }else if request.show_shell{bus.send(Message::Activate(Route::new("home","")))}
            })?;
            Ok(Some(Self{_pipe:server,_lock:lock}))
        }
        #[cfg(unix)] {
            use std::os::unix::{net::UnixDatagram,fs::PermissionsExt};
            let socket=state.join("ui.sock");
            if !primary{
                let client=UnixDatagram::unbound()?;
                let data=serde_json::to_vec(route)?;
                for _ in 0..10{
                    if client.send_to(&data,&socket).is_ok(){return Ok(None)}
                    std::thread::sleep(Duration::from_millis(35));
                }
                bail!("现有窗口未响应")
            }
            if socket.exists(){std::fs::remove_file(&socket)?;}
            let server=UnixDatagram::bind(&socket)?;
            std::fs::set_permissions(&socket,std::fs::Permissions::from_mode(0o600))?;
            std::thread::Builder::new().name("window-activation".into()).spawn(move||{
                let mut buffer=[0;32768];
                while let Ok(n)=server.recv(&mut buffer){
                    if let Ok(r)=serde_json::from_slice::<Route>(&buffer[..n])&&r.valid(){bus.send(Message::Activate(r))}
                }
            })?;
            Ok(Some(Self{socket,_lock:lock}))
        }
    }
}
