//! Static desktop registrations and validated user-defined web shortcuts.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize,Serialize};
use serde_json::Value;
use std::{collections::HashSet,env,fs,path::{Path,PathBuf},sync::LazyLock};

#[derive(Debug,Clone,Serialize,Deserialize)]
#[serde(rename_all="camelCase")]
pub struct Page {pub id:String,pub surface_id:String,pub title:String,pub kind:String,pub source:String}
#[derive(Debug,Clone,Serialize,Deserialize)]
pub struct Tool {
    pub id:String, pub module:String, pub package:String, pub title:String, pub description:String,
    pub category:String,pub icon:String,pub version:String,pub mac:bool,
    pub primary:String,pub pages:Vec<Page>,pub units:Vec<String>,pub commands:Vec<Value>,
    pub shortcuts:Value,#[serde(default)] pub hotkeys:Value,pub activation:Value,pub schema:Value,pub permissions:Value,
}
pub static ALL:LazyLock<Vec<Tool>>=LazyLock::new(||
    serde_json::from_str(include_str!(concat!(env!("OUT_DIR"),"/catalog.json"))).expect("validated desktop catalog"));
pub fn desktop_tools()->impl Iterator<Item=&'static Tool>{
    ALL.iter().filter(|t| !cfg!(target_os="macos") || t.mac)
}
pub fn find(id:&str)->Option<&'static Tool>{
    desktop_tools().find(|t| t.id==id || t.module==id)
}
pub fn data_root()->Result<PathBuf>{
    if let Some(path)=env::var_os("MPT_DATA_ROOT").filter(|s|!s.is_empty()){return Ok(PathBuf::from(path))}
    Ok(dirs::data_local_dir().context("no user data directory")?.join("MyPowerTools"))
}
pub fn safe_id(id:&str)->bool{
    !id.is_empty() && id.len()<=128 && !id.starts_with('.') && !id.ends_with('.')
        && !id.contains("..") && id.bytes().all(|v|v.is_ascii_alphanumeric()||b"-._".contains(&v))
}
pub fn web_url(raw:&str)->Result<url::Url>{
    let url=url::Url::parse(raw)?;
    ensure!(matches!(url.scheme(),"http"|"https") && url.host().is_some()
         && url.username().is_empty() && url.password().is_none(),"expected a web URL without credentials");
    Ok(url)
}
pub fn read_quick_panels(roots:&[PathBuf])->Vec<Tool>{
    let mut seen=HashSet::new();
    let mut panels=vec![];
    for root in roots{
        let Ok(entries)=fs::read_dir(root) else{continue};
        for entry in entries.flatten(){
            let path=entry.path();
            let Some(id)=path.file_name().and_then(|v|v.to_str()).and_then(|v|v.strip_suffix(".mpt.json")) else {continue};
            if !safe_id(id) || !entry.file_type().is_ok_and(|t|t.is_file()) || !entry.metadata().is_ok_and(|m|m.len()<65536){continue}
            if let Ok(t)=panel(&path,id) {
                if seen.insert(t.id.to_lowercase()){panels.push(t)}
            }
        }
    }
    panels.sort_by(|a,b|a.id.cmp(&b.id));
    panels
}
fn panel(path:&Path,id:&str)->Result<Tool>{
    let data=fs::read_to_string(path)?;
    let doc:Value=serde_json::from_str(data.trim_start_matches('\u{feff}'))?;
    let source=web_url(doc["url"].as_str().context("url")?)?.to_string();
    let title=doc["title"].as_str().context("title")?.trim().to_owned();
    ensure!(!title.is_empty() && title.len()<=512,"invalid title");
    let id=format!("custom.{id}");
    Ok(Tool {module:id.clone(),package:id.clone(),version:"1".into(), title:title.clone(),
       description:String::new(),category:"网页".into(),icon:"globe".into(),mac:true,primary:"main".into(),
       pages:vec![Page{id:"main".into(),surface_id:format!("{id}.main"),title,kind:"web".into(),source}],
       id,units:vec![],commands:vec![],shortcuts:Value::Null,hotkeys:Value::Null,activation:Value::Null,schema:Value::Null,permissions:Value::Null})
}

#[cfg(test)]
mod tests{
 use super::*;
 #[test]fn registrations(){
    assert_eq!(ALL.len(),16);assert_eq!(ALL.iter().filter(|t|t.mac).count(),10);
    assert_eq!(ALL.iter().map(|t|t.pages.len()).sum::<usize>(),19);
    assert_eq!(ALL.iter().flat_map(|t|t.pages.iter()).filter(|p|p.kind=="cpui").count(),18);
    for tool in ALL.iter(){assert!(safe_id(&tool.id) && safe_id(&tool.module)); assert!(!tool.commands.is_empty());}
 }
 #[test]fn user_panels_are_data_only(){
    let d=tempfile::tempdir().unwrap();
    for (file,url) in [("viewer","https://example.test/"),("exe","file:///c:/a"),("login","https://user:pw@example.test/")]{
       fs::write(d.path().join(format!("{file}.mpt.json")),serde_json::json!({"title":"网页","url":url}).to_string()).unwrap();
    }
    let result=read_quick_panels(&[d.path().to_owned(),d.path().to_owned()]);
    assert_eq!(result.len(),1); assert_eq!(result[0].id,"custom.viewer");
    for id in ["/","a:b","..","x/../q","foo\\bar","..config","x."]{assert!(!safe_id(id))}
 }
}
