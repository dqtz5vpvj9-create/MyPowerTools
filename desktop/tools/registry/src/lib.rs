//! First-party commands resolve exclusively to known modules.
use mpt_catalog::Tool;
pub fn owner(command: &str) -> Option<&'static Tool> {
    mpt_catalog::desktop_tools().find(|tool| {
        tool.commands.iter().any(|cmd| cmd["id"] == command)
            || [tool.id.as_str(), tool.module.as_str()].into_iter()
                .any(|prefix| command.strip_prefix(prefix).is_some_and(|suffix| suffix.starts_with('.')))
    })
}

#[cfg(test)]
mod tests {
    #[test] fn every_command_resolves_to_one_owner() {
        for tool in mpt_catalog::desktop_tools(){
            for cmd in &tool.commands {
                let name=cmd["id"].as_str().unwrap();
                assert_eq!(super::owner(name).map(|t| &t.id),Some(&tool.id),"{name}");
            }
        }
        assert!(super::owner("file-transfer-forged.command").is_none());
    }
}

use std::path::{Path,PathBuf};
use anyhow::{bail,Result};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub fn notification_root(root:&Path)->PathBuf{
    let standard=root.join("state/tools/remote-notifications");
    let legacy=root.join("RemoteNotifications");
    if standard.join("settings.json").exists()||!legacy.join("settings.json").exists(){standard}else{legacy}
}

pub async fn execute(root:&Path,command:&str,args:Value)->Result<Value>{
    execute_with_cancel(root,command,args,CancellationToken::new()).await
}
pub async fn execute_with_cancel(root:&Path,command:&str,args:Value,cancel:CancellationToken)->Result<Value>{
    if cancel.is_cancelled(){bail!("操作已取消")}
    #[cfg(windows)]
    if command.starts_with("ddns."){
        let runtime=mpt_ddns::DdnsRuntime::production()?;
        return mpt_ddns::execute_with_cancel(root,command,args,&runtime,Some(&cancel)).await;
    }
    let Some(tool)=owner(command) else {bail!("unknown command: {command}")};
    match tool.id.as_str(){
        "adb-forwarder" => mpt_adb_forwarder::execute_with_cancel(root, match command{
           "adb-forwarder.state"|"adb-forwarder.refresh"|"adb-forwarder.getSettings"|"adb-forwarder.updateSettings" => &command["adb-forwarder.".len()..],
           _=>command,
       }, args,cancel).await,
        "remote-commands" => mpt_remote_commands::execute(&root.join("state/tools/remote-commands"), command, args).await,
        "remote-notifications" => mpt_remote_notifications::execute(&notification_root(root), command, args).await,
        "remote-tool-gateway" => mpt_remote_tool_gateway::execute(&root.join("state/tools/remote-tool-gateway"), command, args).await,
        "screenease" => mpt_screenease::execute(&root.join("state/tools/screenease"), command, args).await,
        "file-transfer" => mpt_transfer::execute(root, command, args).await,
        "doubao-agent" => mpt_doubao_agent::execute(root, command, args).await,
        "paste-image" => mpt_paste_image::execute(&root.join("state/tools/paste-image"), command, args).await,
        "screenshot" => mpt_screenshot::execute(&root.join("state/tools/screenshot"), command, args).await,
        "smartbird-thermostat" => mpt_smartbird_thermostat::execute(root, command, args).await,
        #[cfg(windows)]
        "input-monitor" => mpt_input_monitor::execute(&root.join("state/tools/input-monitor"), command, args).await,
        #[cfg(windows)]
        "ime-manager" => mpt_ime_manager::execute(root, command, args).await,
        #[cfg(windows)]
        "nssm-manager" => mpt_nssm_manager::execute(&root.join("state/tools/nssm-manager"), command, args).await,
        #[cfg(windows)]
        "xbrd" => mpt_xbrd::execute(root, command, args).await,
        #[cfg(windows)]
        "audio-relay" => mpt_audio_relay::execute(root, command, args).await,
        #[cfg(windows)]
        "local-lag-cleaner" => {
            let broker=mpt_local_lag_cleaner::broker_bridge::MptBrokerGateway::for_current_host(
                root.join("state/broker/requests"),root.join("logs/rust-broker.jsonl"));
            mpt_local_lag_cleaner::execute_with_broker(root, command, args, std::sync::Arc::new(broker)).await
        },
        _=>bail!("command is unavailable for {}: {command}",tool.id),
    }
}

pub async fn run(root:PathBuf,unit:String,cancel:CancellationToken)->Result<()>{
    match unit.as_str(){
        "file-transfer.service"=>mpt_transfer::run(root,unit,cancel).await,
        "remote-tool-gateway.service"=>mpt_remote_tool_gateway::run(root.join("state/tools/remote-tool-gateway"),unit,cancel).await,
        "screenease.service"=>mpt_screenease::run(root.join("state/tools/screenease"),unit,cancel).await,
        "doubao-agent.controller.service"=>mpt_doubao_agent::run(root,unit,cancel).await,
        #[cfg(windows)]
        "input-monitor.service"=>mpt_input_monitor::run(root.join("state/tools/input-monitor"),unit,cancel).await,
        "adb-forwarder.service"=>mpt_adb_forwarder::run(root,unit,cancel).await,
        #[cfg(windows)]
        "ddns.service"=>mpt_ddns::run(root,unit,cancel).await,
        "remote-notifications.service"=>mpt_remote_notifications::run(notification_root(&root),unit,cancel).await,
        #[cfg(windows)]
        "xbrd.mem.service"|"xbrd.codex-quota.service"=>mpt_xbrd::run(root,unit,cancel).await,
        _=>bail!("unknown desktop unit: {unit}"),
    }
}
