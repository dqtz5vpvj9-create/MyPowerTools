//! MyPowerTools desktop app. All owned views share one CPUI context. No runtime
//! loading of tool assemblies, user-supplied binaries or web front ends.
mod activation;
mod client;
mod external;
mod shortcut_actions;
mod update;
mod pages;
mod tool_readiness;
use tool_readiness::Readiness;
#[cfg(windows)] mod rest;
use activation::{Options,Route};
use anyhow::{Result,Context};
use clap::Parser;
use cpui::{App,AppControl,Appearance,Locale,Ui,Window};
use pages::{Intent,Pages};
use serde::{Deserialize,Serialize};
use serde_json::{Value,json};
use std::{collections::{HashMap,VecDeque},path::{Path,PathBuf},sync::{Arc,OnceLock,mpsc},time::{Duration,Instant}};
use tokio::sync::mpsc as async_queue;

const DEFAULT_WINDOW_WIDTH: f32 = 1180.0;
const DEFAULT_WINDOW_HEIGHT: f32 = 760.0;
const MIN_WINDOW_WIDTH: f32 = 760.0;
const MIN_WINDOW_HEIGHT: f32 = 520.0;
const MAX_WINDOW_DIM: f32 = 16_384.0;
const MIN_VALID_COORD: f32 = -10_000.0;
const MAX_VALID_COORD: f32 = 32_000.0;
const MIN_VALID_WIDTH: f32 = 300.0;
const MIN_VALID_HEIGHT: f32 = 200.0;
const PLACEMENT_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

fn normalize_ui_scale(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "compact" => "compact",
        "comfortable" => "comfortable",
        "large" => "large",
        _ => "standard",
    }
}

fn ui_scale_zoom(raw: &str) -> f32 {
    match normalize_ui_scale(raw) {
        "compact" => 0.90,
        "comfortable" => 1.15,
        "large" => 1.30,
        _ => 1.0,
    }
}

fn parse_appearance(raw: &str) -> Appearance {
    match raw.trim().to_ascii_lowercase().as_str() {
        "light" => Appearance::Light,
        "dark" => Appearance::Dark,
        _ => Appearance::System,
    }
}

fn load_saved_shell_preferences(root: &Path) -> (String, String) {
    let path = root.join("state").join("shell-preferences.json");
    let Ok(raw) = std::fs::read_to_string(path) else {
        return ("system".to_owned(), "standard".to_owned());
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return ("system".to_owned(), "standard".to_owned());
    };
    let theme = match val.get("theme").and_then(Value::as_str).unwrap_or("system").trim().to_ascii_lowercase().as_str() {
        "light" => "light",
        "dark" => "dark",
        _ => "system",
    }
    .to_owned();
    let ui_scale = normalize_ui_scale(val.get("uiScale").and_then(Value::as_str).unwrap_or("standard")).to_owned();
    (theme, ui_scale)
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct WindowPlacement {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    #[serde(default)]
    maximized: bool,
}

impl WindowPlacement {
    fn is_valid_geometry(x: f32, y: f32, width: f32, height: f32) -> bool {
        x.is_finite()
            && y.is_finite()
            && width.is_finite()
            && height.is_finite()
            && (MIN_VALID_COORD..=MAX_VALID_COORD).contains(&x)
            && (MIN_VALID_COORD..=MAX_VALID_COORD).contains(&y)
            && (MIN_VALID_WIDTH..=MAX_WINDOW_DIM).contains(&width)
            && (MIN_VALID_HEIGHT..=MAX_WINDOW_DIM).contains(&height)
    }

    fn validated(self) -> Option<Self> {
        if !Self::is_valid_geometry(self.x, self.y, self.width, self.height) {
            return None;
        }
        Some(Self {
            x: self.x.round(),
            y: self.y.round(),
            width: self.width.round().clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_DIM),
            height: self.height.round().clamp(MIN_WINDOW_HEIGHT, MAX_WINDOW_DIM),
            maximized: self.maximized,
        })
    }

    fn path(root: &Path) -> PathBuf {
        root.join("state").join("window-placement.json")
    }

    fn load(root: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(Self::path(root)).ok()?;
        serde_json::from_str::<Self>(&raw).ok()?.validated()
    }

    fn save(&self, root: &Path) -> Result<()> {
        let valid = self.validated().context("拒绝保存无效的窗口位置")?;
        let path = Self::path(root);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let payload = serde_json::to_string_pretty(&valid)?;
        std::fs::write(&tmp, payload)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }
}

fn reposition_for_work_areas(
    placement: WindowPlacement,
    work_areas: &[(cpui::Rect, bool)],
) -> Option<(f32, f32)> {
    if work_areas.is_empty() {
        return None;
    }
    if work_areas
        .iter()
        .any(|(area, _)| area.contains(placement.x, placement.y))
    {
        return None;
    }
    let target = work_areas
        .iter()
        .find(|(_, primary)| *primary)
        .or_else(|| work_areas.first())
        .map(|(area, _)| *area)?;
    let margin = 40.0_f32;
    let max_x = (target.right() - placement.width.min(target.w)).max(target.x);
    let max_y = (target.bottom() - placement.height.min(target.h)).max(target.y);
    let x = (target.x + margin).min(max_x).max(target.x).round();
    let y = (target.y + margin).min(max_y).max(target.y).round();
    Some((x, y))
}

#[derive(Default)]
struct PlacementTracker {
    root: Option<PathBuf>,
    current: Option<WindowPlacement>,
    last_saved: Option<WindowPlacement>,
    dirty_since: Option<Instant>,
    needs_monitor_check: bool,
}

impl PlacementTracker {
    fn attach(&mut self, root: PathBuf, saved: Option<WindowPlacement>) {
        self.root = Some(root);
        self.current = saved;
        self.last_saved = saved;
        self.dirty_since = None;
        self.needs_monitor_check = saved.is_some();
    }

    fn observe(&mut self, ui: &mut Ui<'_>) {
        if self.needs_monitor_check {
            let monitors = ui.monitors();
            if !monitors.is_empty() {
                self.needs_monitor_check = false;
                if let Some(saved) = self.current {
                    let areas: Vec<_> = monitors
                        .iter()
                        .map(|m| (m.work_area, m.primary))
                        .collect();
                    if let Some((nx, ny)) = reposition_for_work_areas(saved, &areas) {
                        ui.set_window_position(nx, ny);
                        self.current = Some(WindowPlacement {
                            x: nx,
                            y: ny,
                            ..saved
                        });
                        if self.dirty_since.is_none() {
                            self.dirty_since = Some(Instant::now());
                        }
                        return;
                    }
                }
            }
        }
        let maximized = ui.window_maximized();
        let pos = ui.window_position();
        let zoom = ui.zoom().max(0.5);
        let raw_size = ui.window_size();
        let size = (raw_size.0 * zoom, raw_size.1 * zoom);
        self.record_sample(pos, size, maximized, Instant::now());
    }

    fn record_sample(
        &mut self,
        pos: Option<(f32, f32)>,
        size: (f32, f32),
        maximized: bool,
        now: Instant,
    ) {
        if let Some((x, y)) = pos {
            if !WindowPlacement::is_valid_geometry(x, y, size.0, size.1) {
                return;
            }
            if maximized {
                self.current = match self.current {
                    Some(prev) => Some(WindowPlacement {
                        maximized: true,
                        ..prev
                    }),
                    None => WindowPlacement {
                        x,
                        y,
                        width: DEFAULT_WINDOW_WIDTH,
                        height: DEFAULT_WINDOW_HEIGHT,
                        maximized: true,
                    }
                    .validated(),
                };
            } else if let Some(valid) = (WindowPlacement {
                x,
                y,
                width: size.0,
                height: size.1,
                maximized: false,
            })
            .validated()
            {
                self.current = Some(valid);
            }
        }

        if self.current != self.last_saved {
            match self.dirty_since {
                None => self.dirty_since = Some(now),
                Some(since) if now.saturating_duration_since(since) >= PLACEMENT_SAVE_DEBOUNCE => {
                    self.flush();
                }
                Some(_) => {}
            }
        } else {
            self.dirty_since = None;
        }
    }

    fn flush(&mut self) {
        let (Some(root), Some(placement)) = (&self.root, self.current) else {
            return;
        };
        if self.last_saved == Some(placement) {
            self.dirty_since = None;
            return;
        }
        if placement.save(root).is_ok() {
            self.last_saved = Some(placement);
            self.dirty_since = None;
        }
    }
}

impl Drop for PlacementTracker {
    fn drop(&mut self) {
        self.flush();
    }
}

#[derive(Clone)]
struct Bus { send:mpsc::Sender<Message>, waker:Arc<OnceLock<cpui::Waker>> }
impl Bus{
    fn send(&self,msg:Message){
        if self.send.send(msg).is_ok()&&let Some(waker)=self.waker.get(){waker.wake()}
    }
}
#[derive(Clone)]
struct Action{
    route:String,
    command:String,
    args:Value,
    serial:u64,
}
enum Message{
    Activate(Route),
    Close,
    Offline(String),
    Snapshot(Value),
    Log(Value),
    Event(u64,String,String,Value),
    Shortcut(Value),
    Reply(Action,Result<Value>),
}

fn merge(dst:&mut Value,src:Value){
    if let Some(target)=dst.as_object_mut()&&let Value::Object(map)=src{target.extend(map);}
}
fn set_favorites(s:&mut Value){
    let favorites=s["favorites"].take();
    if let Some(tools)=s["tools"].as_array_mut(){
        for t in tools{
            t["favorite"]=json!(favorites.as_array().is_some_and(|a|a.contains(&t["id"])));
        }
    }
    s["favorites"]=favorites;
}

struct Desktop {
    shell:mpt_workspace::Workspace,
    pages:Pages,
    current:Route,
    previous:Route,
    data:Value,
    local:HashMap<String,Value>,
    read_states:HashMap<String,Readiness>,
    recent:VecDeque<String>,
    pending:HashMap<String,u64>,
    serial:u64,
    rx:mpsc::Receiver<Message>,
    tx:async_queue::Sender<Action>,
    bus:Bus,
    start:Option<(PathBuf,async_queue::Receiver<Action>,tokio::runtime::Handle)>,
    connected:bool,
    closing:bool,
    focus:bool,
    event_seq:u64,
    applied_theme:String,
    applied_zoom:f32,
    placement:PlacementTracker,
    #[cfg(windows)] rest:rest::Rest,
}

impl Desktop {
    fn new(route:Route,tx:async_queue::Sender<Action>,saved_theme:String,saved_ui_scale:String)->Self{
        let (send,rx)=mpsc::channel();
        #[cfg(windows)] let prompt=rest::matches_route(&route);
        #[cfg(windows)] let route=if prompt{Route::new("home","")}else{route};
        #[cfg(windows)] let mut rest=rest::Rest::default();
        #[cfg(windows)] {rest.only=prompt;rest.requested=prompt;}
        let bus=Bus{send,waker:Arc::new(OnceLock::new())};
        let initial_zoom=ui_scale_zoom(&saved_ui_scale);
        Self{#[cfg(windows)] rest,shell:Default::default(),pages:Default::default(),current:route,previous:Route::new("home",""),
            data:json!({"connected":false,"_busy":false,"theme":saved_theme,"uiScale":saved_ui_scale,"logs":[],"moduleSettings":{}}),
            local:HashMap::new(),read_states:HashMap::new(),recent:VecDeque::new(),pending:HashMap::new(),serial:0,
            rx,tx,bus,start:None,connected:false,closing:false,focus:false,event_seq:0,
            applied_theme:saved_theme,applied_zoom:initial_zoom,placement:PlacementTracker::default()}
    }
    fn key(&self)->&str{&self.current.id}
    fn tool(&self,key:&str)->Option<&Value>{
        self.data["tools"].as_array()?.iter().find(|t|t["id"]==key)
    }
    fn is_tool(&self,key:&str)->bool{
        self.tool(key).is_some_and(|t|t["enabled"]==true)
    }
    fn error(&mut self,text:impl Into<String>){
        self.data["_error"]=json!(text.into());
    }
    fn publish_read_states(&mut self) {
        let Some(tools)=self.data["tools"].as_array_mut() else{return};
        for tool in tools {
            let Some(id)=tool["id"].as_str() else{continue};
            let state=self.read_states.get(id).copied().unwrap_or(Readiness::Unchecked);
            let (label,hint)=match state {
                Readiness::Unchecked=>("unchecked",""),
                Readiness::Loading=>("loading","正在读取"),
                Readiness::Ready=>("ready",""),
                Readiness::Action(hint)=>("action",hint),
                Readiness::Retry=>("retry","打开重试"),
            };
            tool["readState"]=json!(label);
            tool["readHint"]=json!(hint);
        }
    }
    fn send(&mut self,command:&str,args:Value){
        let key=self.current.id.clone();
        if !self.connected&&command!="refresh"{return}
        self.serial+=1;
        let serial=self.serial;
        let action=Action{route:key.clone(),command:command.to_owned(),args,serial};
        if self.tx.try_send(action).is_err(){self.error("操作队列已满，稍后可重试");return}
        if !matches!(command,"opened"|"favorite"|"refresh"|"cancel"){
            self.pending.insert(key.clone(),serial);
            if pages::first_read(&key)==Some(command) {
                self.read_states.insert(key.clone(),Readiness::Loading);
                self.publish_read_states();
            }
            if let Some(tool)=self.local.get_mut(&key){
                tool["_busy"]=json!(true);
                tool["_error"]=json!("");
            }
        }
        self.error("");
    }

    fn navigate(&mut self,mut route:Route){
        if !route.valid(){self.error("无效的工具入口");return}
        if route.id=="palette"&&self.key()!="palette"{self.previous=self.current.clone();}
        if let Some(tool)=self.tool(&route.id){
            if tool["enabled"]==false{
                self.current=Route::new("modules","");
                self.error("工具已关闭，可在模块管理中启用");
                return
            }
            if route.page.is_empty(){route.page=tool["primary"].as_str().unwrap_or_default().to_owned();}
        }
        self.error("");
        self.current=route;
        self.open_current();
        if let Some(waker)=self.bus.waker.get(){waker.wake();}
    }

    fn open_current(&mut self){
        let key=self.current.id.clone();
        if !self.connected{return}
        #[cfg(windows)]
        if key=="ddns"{
            self.local.entry(key.clone()).or_insert_with(||json!({}));
            if !self.pending.contains_key(&key){self.send("ddns.status",json!({}));}
            return
        }
        if !self.is_tool(&key){return}
        self.recent.retain(|id|id!=&key);
        self.recent.push_front(key.clone());
        // Retain a few recent forms, but release image buffers and drafts of
        // older tools. All long-running work belongs to the other process.
        while self.recent.len()>4 {
            if let Some(id)=self.recent.pop_back(){
                self.pages.unload(&id);
                self.local.remove(&id);
                self.pending.remove(&id);
                if self.read_states.get(&id)==Some(&Readiness::Loading){self.read_states.remove(&id);}
            }
        }
        let state=self.local.entry(key.clone()).or_insert_with(||json!({"_busy":false,"_error":""}));
        state["_route"]=json!(self.current.page);
        self.send("opened",json!({"id":key}));
        if self.pending.contains_key(&key){return}
        if key=="remote-notifications"&&!self.current.uri.is_empty(){
            let uri=std::mem::take(&mut self.current.uri);
            self.send("remote-notifications.activate",json!({"activationUri":uri}));
        }else if key=="xbrd"&&self.current.page=="panel"{
            self.current.page="sources".into();
            self.send("xbrd.open.panel",json!({}));
        }else if key.starts_with("custom."){
            if let Some(t)=self.tool(&key){self.send("web.open",json!({"url":t["routes"][0]["source"]}));}
        }else if let Some(command)=pages::first_read(&key){
            self.send(command,json!({}));
        }
    }

    fn intent(&mut self,(mut name,mut args):Intent){
        if name=="navigate"{
            self.navigate(Route::from_event(&args));
            return
        }
        if name=="palette" {
            if self.key()=="palette"{self.navigate(self.previous.clone());}
            else{self.navigate(Route::new("palette",""))}
            return
        }
        if name=="close"{
            self.navigate(self.previous.clone());
            return
        }
        if self.key()=="adb-forwarder"&&matches!(name.as_str(),"state"|"refresh"|"getSettings"|"updateSettings"){
            name=format!("adb-forwarder.{name}");
        }
        if name=="favorite"{
            let id=args["id"].as_str().unwrap_or_default();
            let was=self.tool(id).is_some_and(|t|t["favorite"]==true);
            args["favorite"]=json!(!was);
        }
        if name=="theme"{
            if let Some(theme)=args["theme"].as_str(){
                self.data["theme"]=json!(theme);
            }
        }
        if name=="ui-scale"{
            if let Some(scale)=args["uiScale"].as_str(){
                self.data["uiScale"]=json!(normalize_ui_scale(scale));
            }
        }
        if name=="logs.export"{
            let text=self.data["logs"].as_array().into_iter().flatten().map(|r|{
                format!("{} [{}] {}  {}\n",r["time"].as_str().unwrap_or_default(),r["level"].as_str().unwrap_or_default(),
                   r["module"].as_str().unwrap_or_default(),r["message"].as_str().unwrap_or_default())
            }).collect::<String>();
            args["text"]=json!(text);
        }
        if let Some(c)=self.data["commands"].as_array().and_then(|a|a.iter().find(|c|c["id"]==name))
            && c["execution"]["type"]=="navigation" && name!="xbrd.open.panel" {
            self.navigate(Route::from_event(&c["execution"]));
            return
        }
        self.send(&name,args);
    }

    fn finish(&mut self,a:Action,result:Result<Value>){
        #[cfg(windows)] if a.route==rest::REPLY{self.rest_reply(a,result);return;}
        let key=&a.route;
        let current=self.key()==key;
        let background=matches!(a.command.as_str(),"opened"|"favorite"|"cancel");
        if !background&&self.pending.get(key)!=Some(&a.serial){return}
        if !background{self.pending.remove(key);}
        let tool=self.is_tool(key)||key=="ddns";
        let error=result.as_ref().err().map(|e|format!("{e:#}")).unwrap_or_default();
        if current&&!error.is_empty(){self.error(&error);}
        let value=result.unwrap_or(Value::Null);
        if tool && pages::first_read(key)==Some(a.command.as_str()) {
            let state=if error.is_empty(){tool_readiness::classify(key,&value)}else{Readiness::Retry};
            self.read_states.insert(key.clone(),state);
            self.publish_read_states();
        }
        match a.command.as_str(){
            "favorite"|"opened"|"theme"|"ui-scale"|"shortcuts.apply"=>{
                if value.is_object(){merge(&mut self.data,value);set_favorites(&mut self.data);self.publish_read_states();}
            }
            "settings.load"|"settings.save"=>{
                if let Some(id)=value["id"].as_str(){
                    let id=id.to_string();self.data["moduleSettings"][id]=value;
                }
            }
            "ota.check"|"ota.apply"=>{if value.is_object(){self.data["ota"]=value;}}
            "web.open"|"xbrd.open.panel"|"cancel"=>{}
            _ if tool=>{
                if let Some(v)=self.local.get_mut(key){
                    let event=v.get_mut("_event").map(Value::take);
                    if value.is_object(){*v=value;}
                    else if !value.is_null(){*v=json!({"data":value});}
                    if let Some(event)=event{v["_event"]=event;}
                    v["_command"]=json!(a.command);
                    v["_error"]=json!(error);
                    v["_revision"]=json!(a.serial);
                }
            }
            _=>{if current{self.data["_result"]=value;}}
        }
        if !background{
            if let Some(v)=self.local.get_mut(key){
                v["_busy"]=json!(false);
                if current{v["_route"]=json!(self.current.page);}
            }
            if current{self.data["_command"]=json!(a.command);}
        }
    }

    fn receive(&mut self,msg:Message){
        match msg{
            Message::Activate(route)=>{
                #[cfg(windows)] {
                    if rest::matches_route(&route){self.request_rest();return;}
                    self.rest.only=false;
                }
                self.navigate(route);self.focus=true;
            }
            Message::Close=>self.closing=true,
            Message::Offline(error)=>{
                self.read_states.clear();
                self.publish_read_states();
                self.connected=false;
                #[cfg(windows)] if !error.is_empty(){if self.rest.only{self.closing=true;}self.rest=Default::default();}
                self.data["connected"]=json!(false);
                self.pending.clear();
                for state in self.local.values_mut(){state["_busy"]=json!(false);}
                self.error(error);
            }
            Message::Snapshot(snapshot)=>{
                let first=!self.connected;
                let registry=snapshot.get("tools").is_some();
                merge(&mut self.data,snapshot);
                self.connected=true;
                if registry{
                    set_favorites(&mut self.data);
                    let retired:Vec<_>=self.local.keys().filter(|key|key.as_str()!="ddns"&&!self.is_tool(key)).cloned().collect();
                    for id in retired{self.local.remove(&id);self.pending.remove(&id);self.pages.unload(&id);}
                    if let Some(list)=self.data["tools"].as_array(){
                        self.read_states.retain(|id,_|list.iter().any(|item|item["id"]==*id && item["enabled"]==true));
                    }
                    self.publish_read_states();
                    if !pages::BUILTINS.contains(&self.key())&&!self.is_tool(self.key()){
                        self.current=Route::new("tools","");
                        self.error("列表已更新，请重新选择工具");
                        return
                    }
                }
                if first{
                    self.error("");self.open_current();
                    #[cfg(windows)] if self.rest.requested{self.request_rest();}
                }
            }
            Message::Reply(a,result)=>self.finish(a,result),
            Message::Log(line)=>{
                let mut dropped=false;
                if let Some(logs)=self.data["logs"].as_array_mut(){
                    if logs.last().is_some_and(|r|r["id"]==line["id"]&&r["time"]==line["time"]){return}
                    if logs.len()>=500{logs.remove(0);dropped=true;}
                    logs.push(line);
                }
                if dropped{self.data["logsDropped"]=json!(self.data["logsDropped"].as_u64().unwrap_or(0)+1);}
            }
            Message::Event(seq,source,kind,payload)=>{
                // The core may restart with a new event counter while this window is still live.
                self.event_seq = self.event_seq.saturating_add(1).max(seq);
                let seq = self.event_seq;
                #[cfg(windows)]
                if kind.starts_with("desktop.rest."){self.rest.apply(&kind,&payload);return}
                let owner=mpt_catalog::find(&source).map(|t|t.id.as_str()).unwrap_or(&source);
                if let Some(v)=self.local.get_mut(owner){
                    v["_event"]=json!({"seq":seq,"type":kind,"payload":payload});
                }
            }
            Message::Shortcut(v)=>{
                if let Some(id) = v["id"].as_str()
                    && let Some(intent) = shortcut_actions::resolve(id,&self.data)
                {
                    self.intent(intent);
                    self.focus=true;
                }
            }
        }
    }
}

impl Desktop{
    fn draw(&mut self,ui:&mut Ui<'_>){
        let key=self.current.id.clone();
        self.data["_route"]=json!(key);
        self.data["_busy"]=json!(self.pending.contains_key(&key));
        let mut event=None;
        let mut action=None;
        let route=&self.current;
        let pages=&mut self.pages;
        let shell=&mut self.shell;
        let data=&self.data;
        #[cfg(windows)]
        if key == "input-monitor" {
            let state = self.local.entry(key.clone()).or_insert_with(||json!({}));
            if state["_externalRestWindow"] != true { state["_externalRestWindow"] = json!(true); }
        }
        let tool=self.local.get(&key).unwrap_or(&Value::Null);
        ui.column().fill().children(|ui|{
            if let Some(error)=data["_error"].as_str().filter(|s|!s.is_empty()){
                ui.row().w_fill().items_center().p(8).gap(10).children(|ui|{
                    ui.text(error).text_sm().truncate();
                    ui.spacer();
                    if ui.button(if self.connected{"关闭提示"}else{"重新连接"}).outline().clicked(){
                        action=Some((if self.connected{"dismiss"}else{"refresh"}.to_owned(),json!({})));
                    }
                });
            }
            event=shell.show(ui,&key,data,|ui|{
                if data["connected"]!=true {
                    ui.column().fill().center().gap(10).children(|ui|{
                        ui.spinner().size(18);
                        ui.text("正在连接本机核心").muted();
                        if ui.button("重新连接").outline().clicked(){action=Some(("refresh".into(),json!({})))}
                    });
                    return
                }
                action=pages.render(ui,route,data,tool);
            });
        });
        if let Some((name,args))=event.or(action){
            if name=="dismiss"{self.error("");}else{self.intent((name,args));}
        }
    }
}

impl App for Desktop{
    fn ui(&mut self,ui:&mut Ui<'_>){
        #[cfg(windows)] if self.rest_ui(ui){return;}
        #[cfg(windows)] let track_main = ui.window() == Window::MAIN && !self.rest.only;
        #[cfg(not(windows))] let track_main = ui.window() == Window::MAIN;
        if track_main {
            self.placement.observe(ui);
        }
        let desired_theme = self.data["theme"].as_str().unwrap_or("system");
        if self.applied_theme != desired_theme {
            ui.set_appearance(parse_appearance(desired_theme));
            self.applied_theme = desired_theme.to_owned();
        }
        let desired_zoom = ui_scale_zoom(self.data["uiScale"].as_str().unwrap_or("standard"));
        if (self.applied_zoom - desired_zoom).abs() > 0.001 {
            ui.set_zoom(desired_zoom);
            self.applied_zoom = desired_zoom;
        }
        self.draw(ui);
    }
    fn close_requested(&mut self, window:Window)->bool{
        #[cfg(windows)] self.rest_close(window);
        if window == Window::MAIN {
            self.placement.flush();
        }
        true
    }
    fn update(&mut self,app:&mut AppControl<'_>){
        let _=self.bus.waker.set(app.waker());
        if let Some((root,rx,handle))=self.start.take(){
            handle.spawn(client::drive(root,rx,self.bus.clone()));
        }
        for i in 0..128 {
            let Ok(message)=self.rx.try_recv()else{break};
            self.receive(message);
            if i==127{app.waker().wake();}
        }
        #[cfg(windows)] self.rest.sync(app);
        if app.windows().is_empty()||self.closing{
            self.placement.flush();
            app.quit();
        }else if std::mem::take(&mut self.focus){
            app.show_window(Window::MAIN);
            app.focus_window(Window::MAIN);
        }
    }
}

pub fn run()->Result<()>{
    let options=Options::parse();
    let route=options.route()?;
    let root=match options.data_root{Some(root)=>root,None=>mpt_catalog::data_root()?};
    let (tx,requests)=async_queue::channel(48);
    let (saved_theme, saved_ui_scale) = load_saved_shell_preferences(&root);
    let initial_appearance = parse_appearance(&saved_theme);
    let initial_zoom = ui_scale_zoom(&saved_ui_scale);
    let mut desktop=Desktop::new(route.clone(),tx,saved_theme,saved_ui_scale);
    let Some(_instance)=activation::Instance::acquire(&root,&route,desktop.bus.clone())? else{return Ok(())};
    let saved_placement=WindowPlacement::load(&root);
    desktop.placement.attach(root.clone(),saved_placement);
    let runtime=tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all()
        .thread_name("desktop-io").build().context("无法初始化桌面通信")?;
    desktop.start=Some((root,requests,runtime.handle().clone()));
    let title=if std::env::var_os("MPT_RUST_DEV").is_some(){"MyPowerTools Dev"}else{"MyPowerTools"};
    let settings=cpui::Options::new(title).min_size(MIN_WINDOW_WIDTH,MIN_WINDOW_HEIGHT)
        .themes(mpt_workspace::light_theme(),mpt_workspace::dark_theme())
        .appearance(initial_appearance)
        .zoom(initial_zoom)
        .locale(Locale::zh_cn());
    let settings=if let Some(p)=saved_placement{
        settings.size(p.width,p.height).position(p.x,p.y).maximized(p.maximized)
    }else{
        settings.size(DEFAULT_WINDOW_WIDTH,DEFAULT_WINDOW_HEIGHT).centered()
    };
    #[cfg(windows)] let settings=settings.visible(!desktop.rest.only);
    let result=cpui::run(settings,desktop).map_err(|e|anyhow::anyhow!("{e}"));
    runtime.shutdown_timeout(Duration::from_millis(250));
    result
}

#[cfg(test)]
mod window_placement_tests {
    use super::*;

    #[test]
    fn placement_round_trip_and_clamping() {
        let dir = tempfile::tempdir().expect("tempdir");
        let saved = WindowPlacement {
            x: 120.4,
            y: 85.6,
            width: 500.0,
            height: 300.0,
            maximized: false,
        };
        saved.save(dir.path()).expect("save placement");
        let loaded = WindowPlacement::load(dir.path()).expect("load placement");
        assert_eq!(
            loaded,
            WindowPlacement {
                x: 120.0,
                y: 86.0,
                width: MIN_WINDOW_WIDTH,
                height: MIN_WINDOW_HEIGHT,
                maximized: false,
            }
        );
    }

    #[test]
    fn placement_rejects_minimized_and_invalid_geometry() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Windows minimized bogus position (-32000, -32000).
        assert!(
            WindowPlacement {
                x: -32_000.0,
                y: -32_000.0,
                width: 1180.0,
                height: 760.0,
                maximized: false,
            }
            .validated()
            .is_none()
        );
        // Tiny collapsed size.
        assert!(
            WindowPlacement {
                x: 100.0,
                y: 100.0,
                width: 160.0,
                height: 28.0,
                maximized: false,
            }
            .validated()
            .is_none()
        );
        // Non-finite values.
        assert!(
            WindowPlacement {
                x: f32::NAN,
                y: 100.0,
                width: 1180.0,
                height: 760.0,
                maximized: false,
            }
            .validated()
            .is_none()
        );

        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(
            state_dir.join("window-placement.json"),
            r#"{"x":-32000,"y":-32000,"width":1000,"height":700,"maximized":false}"#,
        )
        .unwrap();
        assert!(WindowPlacement::load(dir.path()).is_none());
    }

    #[test]
    fn tracker_preserves_normal_geometry_when_maximized_or_minimized() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tracker = PlacementTracker::default();
        tracker.attach(dir.path().to_path_buf(), None);

        let t0 = Instant::now();
        tracker.record_sample(Some((140.0, 90.0)), (1280.0, 820.0), false, t0);
        // Debounced: not written yet before 500ms.
        assert!(WindowPlacement::load(dir.path()).is_none());

        // Maximizing preserves normal geometry while flipping maximized=true.
        let t1 = t0 + Duration::from_millis(600);
        tracker.record_sample(Some((-8.0, -8.0)), (1920.0, 1040.0), true, t1);
        let after_max = WindowPlacement::load(dir.path()).expect("saved after debounce");
        assert_eq!(
            after_max,
            WindowPlacement {
                x: 140.0,
                y: 90.0,
                width: 1280.0,
                height: 820.0,
                maximized: true,
            }
        );

        // Minimized sample (-32000, -32000) must be ignored and must not corrupt saved geometry.
        tracker.record_sample(Some((-32_000.0, -32_000.0)), (160.0, 28.0), false, t1 + Duration::from_secs(1));
        tracker.flush();
        assert_eq!(WindowPlacement::load(dir.path()), Some(after_max));
    }

    #[test]
    fn reposition_moves_offscreen_window_into_primary_work_area() {
        let primary = cpui::Rect::new(0.0, 0.0, 1920.0, 1040.0);
        let secondary = cpui::Rect::new(1920.0, 0.0, 1920.0, 1040.0);

        // Already inside secondary monitor -> no reposition needed.
        let on_secondary = WindowPlacement {
            x: 2100.0,
            y: 120.0,
            width: 1180.0,
            height: 760.0,
            maximized: false,
        };
        assert_eq!(
            reposition_for_work_areas(on_secondary, &[(primary, true), (secondary, false)]),
            None
        );

        // Secondary monitor disconnected -> move into primary work area.
        let moved = reposition_for_work_areas(on_secondary, &[(primary, true)])
            .expect("should reposition onto primary");
        assert!(primary.contains(moved.0, moved.1));
        assert_eq!(moved, (40.0, 40.0));
    }

    #[test]
    fn saved_shell_preferences_load_theme_and_ui_scale() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            load_saved_shell_preferences(dir.path()),
            ("system".to_owned(), "standard".to_owned())
        );

        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(
            state_dir.join("shell-preferences.json"),
            r#"{"theme":"Dark","uiScale":"comfortable"}"#,
        )
        .unwrap();
        assert_eq!(
            load_saved_shell_preferences(dir.path()),
            ("dark".to_owned(), "comfortable".to_owned())
        );
        assert!((ui_scale_zoom("compact") - 0.90).abs() < f32::EPSILON);
        assert!((ui_scale_zoom("standard") - 1.0).abs() < f32::EPSILON);
        assert!((ui_scale_zoom("comfortable") - 1.15).abs() < f32::EPSILON);
        assert!((ui_scale_zoom("large") - 1.30).abs() < f32::EPSILON);
        assert!((ui_scale_zoom("invalid") - 1.0).abs() < f32::EPSILON);
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod workbench_tests;

#[cfg(test)]
mod live_snapshot_tests;
