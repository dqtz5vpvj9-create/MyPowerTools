#![cfg_attr(windows,windows_subsystem="windows")]
use clap::Parser;
use mpt_core::{Core,Endpoints};
use std::path::PathBuf;

#[derive(Parser)]
#[command(version,about="MyPowerTools resident desktop core")]
struct Options{
    #[arg(long)] data_root:Option<PathBuf>,
    #[arg(long,alias="endpoint-address")] endpoint:Option<String>,
    #[arg(long)] service_endpoint:Option<String>,
    #[arg(long,alias="no-tray")] headless:bool,
}
fn start(options:Options,root:PathBuf)->anyhow::Result<()>{
    let mut addr=Endpoints::default();
    if let Some(host)=options.endpoint{addr.host=host;}
    if let Some(service)=options.service_endpoint{addr.service=service;}
    let core=Core::open(root)?;
    core.clone().run(addr,!options.headless)?;
    if core.restart_requested(){
        let mut proc=std::process::Command::new(std::env::current_exe()?);
        proc.args(std::env::args_os().skip(1));
        proc.spawn()?;
    }
    Ok(())
}
fn main()->anyhow::Result<()>{
    let options=Options::parse();
    let root=match &options.data_root{Some(p)=>p.clone(),None=>mpt_catalog::data_root()?};
    let result=start(options,root.clone());
    if let Err(e)=&result{
        let _=std::fs::create_dir_all(root.join("logs"));
        let _=std::fs::write(root.join("logs/core-startup-error.log"),format!("{} {e:#}",chrono::Utc::now()));
    }
    result
}
