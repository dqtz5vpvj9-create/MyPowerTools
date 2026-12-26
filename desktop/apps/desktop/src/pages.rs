use crate::Route;
use cpui::Ui;
use serde_json::{json,Value};
pub type Intent = (String,Value);
pub const BUILTINS:&[&str]=&["home","tools","activity","notifications","diagnostics","logs","palette","shortcuts",
    "system","settings","modules","packages","services","permissions", #[cfg(windows)] "ddns"];

/// The data request on opening a page never starts a service, installs a
/// component, performs a capture or alters an account.
pub fn first_read(id:&str)->Option<&'static str>{
    Some(match id{
        #[cfg(windows)] "ddns"=>"ddns.status",
        "adb-forwarder"=>"adb-forwarder.state",
        "file-transfer"=>"file-transfer.inspect",
        "remote-commands"=>"remote-commands.workspace.load",
        "remote-notifications"=>"remote-notifications.state",
        "remote-tool-gateway"=>"remote-tool-gateway.inspect",
        "screenease"=>"screenease.status.summary",
        "screenshot"=>"screenshot.status",
        "paste-image"=>"paste-image.inspect",
        "smartbird-thermostat"=>"smartbird-thermostat.snapshot.get",
        "doubao-agent"=>"doubao-agent.snapshot.local",
        "ime-manager"=>"ime-manager.snapshot",
        "input-monitor"=>"input-monitor.snapshot",
        "local-lag-cleaner"=>"local-lag-cleaner.report.last",
        "nssm-manager"=>"nssm-manager.list",
        "audio-relay"=>"audio-relay.snapshot",
        "xbrd"=>"xbrd.snapshot",
        _=>return None,
    })
}

macro_rules! pages {
    ($($(#[$attr:meta])* $field:ident : $name:literal => $krate:ident),+ $(,)?) => {
        #[derive(Default)]
        pub struct Pages {
            system:mpt_system::Page,
            #[cfg(windows)] ddns:Option<Box<mpt_system::ddns::Page>>,
            activity:mpt_activity::Page,
            palette:mpt_palette::Page,
            $($(#[$attr])* $field:Option<Box<$krate::ui::Page>>,)+
        }
        impl Pages{
            pub fn render(&mut self,ui:&mut Ui<'_>,route:&Route,shell:&Value,data:&Value)->Option<Intent>{
                match route.id.as_str(){
                    #[cfg(windows)] "ddns"=>self.ddns.get_or_insert_with(Default::default).show(ui,data),
                    "notifications"|"logs"|"activity"|"diagnostics"=>self.activity.show(ui,shell),
                    "palette"|"shortcuts"=>self.palette.show(ui,shell),
                    "system"|"settings"|"modules"|"services"|"packages"|"permissions"=>self.system.show(ui,shell),
                    $($(#[$attr])* $name=>self.$field.get_or_insert_with(Default::default).show(ui,data),)+
                    _=>other(ui,route,shell),
                }
            }
            pub fn unload(&mut self,key:&str){
                match key{
                    #[cfg(windows)] "ddns"=>self.ddns=None,
                    $($(#[$attr])* $name=>self.$field=None,)+
                    _=>{}
                }
            }
        }
    }
}
pages!{
    adb:"adb-forwarder"=>mpt_adb_forwarder,
    transfer:"file-transfer"=>mpt_transfer_ui,
    commands:"remote-commands"=>mpt_remote_commands,
    notifications:"remote-notifications"=>mpt_remote_notifications,
    gateway:"remote-tool-gateway"=>mpt_remote_tool_gateway,
    display:"screenease"=>mpt_screenease,
    paste:"paste-image"=>mpt_paste_image,
    screenshot:"screenshot"=>mpt_screenshot,
    thermostat:"smartbird-thermostat"=>mpt_smartbird_thermostat,
    doubao:"doubao-agent"=>mpt_doubao_agent,
    #[cfg(windows)] audio:"audio-relay"=>mpt_audio_relay,
    #[cfg(windows)] ime:"ime-manager"=>mpt_ime_manager,
    #[cfg(windows)] input:"input-monitor"=>mpt_input_monitor,
    #[cfg(windows)] cleanup:"local-lag-cleaner"=>mpt_local_lag_cleaner,
    #[cfg(windows)] nssm:"nssm-manager"=>mpt_nssm_manager,
    #[cfg(windows)] xbrd:"xbrd"=>mpt_xbrd,
}

fn other(ui:&mut Ui<'_>,route:&Route,shell:&Value)->Option<Intent>{
    let mut action=None;
    ui.column().w_fill().p(20).gap(12).children(|ui|{
        if let Some(tool)=shell["tools"].as_array().and_then(|a|a.iter().find(|t|t["id"]==route.id&&t["enabled"]==true))
            &&route.id.starts_with("custom.") {
            ui.text(tool["title"].as_str().unwrap_or("网页快捷方式")).font_semibold();
            let source=tool["routes"][0]["source"].as_str().unwrap_or_default();
            ui.text(source).muted();
            if ui.button("在独立窗口中打开").clicked(){action=Some(("web.open".into(),json!({"url":source})))}
        }else{
            ui.text("此入口当前不可用").font_semibold();
            if ui.button("查看全部工具").clicked(){action=Some(("navigate".into(),json!({"id":"tools"})))}
        }
    });
    action
}
