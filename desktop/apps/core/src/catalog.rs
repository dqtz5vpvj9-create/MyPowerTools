use mpt_catalog::{Tool,desktop_tools,read_quick_panels};
use mpt_protocol::{host::*,json_to_struct};
use serde_json::Value;
use std::{collections::{BTreeMap,HashSet},path::{Path,PathBuf},sync::Arc};
use tonic::Status;

pub struct Catalog{
    pub tools:Vec<Arc<Tool>>,
    pub disabled:HashSet<String>,
}

impl Catalog{
    pub fn new(root:&Path,disabled:HashSet<String>)->Self{
        let mut tools:Vec<_>=desktop_tools().cloned().map(Arc::new).collect();
        tools.extend(Self::discover(root));
        Self{tools,disabled}
    }
    pub fn discover(root:&Path)->Vec<Arc<Tool>>{
        let mut dirs=vec![root.join("custom-tools")];
        if let Ok(file)=std::fs::read_to_string(root.join("settings/tool-directories.json")){
            if let Ok(doc)=serde_json::from_str::<Value>(file.trim_start_matches('\u{feff}')){
                if let Some(paths)=doc.as_array().or_else(||doc["directories"].as_array()){
                    dirs.extend(paths.iter().filter_map(Value::as_str).map(PathBuf::from).filter(|p|p.is_absolute()));
                }
            }
        }
        if let Some(paths)=std::env::var_os("MPT_TOOL_DIRS"){dirs.extend(std::env::split_paths(&paths));}
        read_quick_panels(&dirs).into_iter().map(Arc::new).collect()
    }
    pub fn replace_panels(&mut self,panels:Vec<Arc<Tool>>){
        self.tools.retain(|t|!t.id.starts_with("custom."));
        self.tools.extend(panels);
    }
    pub fn tool(&self,id:&str)->Result<Arc<Tool>,Status>{
        self.tools.iter().find(|t|t.id==id||t.module==id).cloned().ok_or_else(||Status::not_found("unknown module or tool"))
    }
    pub fn enabled(&self,t:&Tool)->bool{!self.disabled.contains(&t.module)}
    pub fn visible(&self,all:bool)->impl Iterator<Item=&Tool>{
        self.tools.iter().filter(move|t|all||self.enabled(t)).map(AsRef::as_ref)
    }
    pub fn state(&self,t:&Tool)->String{if self.enabled(t){"ready"}else{"disabled"}.into()}
    pub fn descriptor(&self,t:&Tool)->ToolDescriptor{
        ToolDescriptor{
            tool_id:t.id.clone(),owner_module_id:t.module.clone(),title:t.title.clone(),
            description:t.description.clone(),icon:t.icon.clone(),category:t.category.clone(),
            primary_route_id:t.primary.clone(),state:self.state(t),state_summary:t.description.clone(),
            availability:if self.enabled(t){"available"}else{"disabled"}.into(),
            tool_type:if t.id.starts_with("custom."){"web"}else{"builtin"}.into(),
            routes:t.pages.iter().map(|p| ToolRoute{
                route_id:p.id.clone(),surface_id:p.surface_id.clone(),title:p.title.clone(),
                icon:t.icon.clone(),surface_kind:p.kind.clone(),source:p.source.clone(),
                open_external:t.id=="xbrd" && p.kind=="web",..Default::default()
            }).collect(),
            home_card:Some(ToolHomeCard{summary:t.description.clone(),primary_action_label:"打开".into(),..Default::default()}),
            commands:t.commands.iter().map(|c|ToolCommand{id:string(c,"id"),title:string(c,"title"),description:string(c,"subtitle"),..Default::default()}).collect(),
            ..Default::default()
        }
    }
    pub fn module(&self,t:&Tool)->ModuleSummary{
        ModuleSummary{module_id:t.module.clone(),package_id:t.package.clone(),display_name:t.title.clone(),state:self.state(t),
            summary:t.description.clone(),enabled:self.enabled(t),permissions:permissions(t),..Default::default()}
    }
    pub fn detail(&self,t:&Tool)->ModuleDetail{
        ModuleDetail{module_id:t.module.clone(),package_id:t.package.clone(),display_name:t.title.clone(),state:self.state(t),
            summary:t.description.clone(),permissions:permissions(t),detail_surface:Some(json_to_struct(&serde_json::json!({
                "toolId":t.id,"routeId":t.primary,"routes":t.pages,"shortcuts":t.shortcuts
            }))),..Default::default()}
    }
    pub fn packages(&self,all:bool)->Vec<PackageSummary>{
        let mut map=BTreeMap::<String,PackageSummary>::new();
        for t in self.visible(all){
            let item=map.entry(t.package.clone()).or_insert_with(||PackageSummary{
                package_id:t.package.clone(),display_name:t.title.clone(),version:t.version.clone(),
                publisher:if t.id.starts_with("custom."){"user"}else{"MyPowerTools"}.into(),
                trust_state:if t.id.starts_with("custom."){"web"}else{"builtin"}.into(),
                trust_policy:if t.id.starts_with("custom."){"isolated"}else{"compiled"}.into(),..Default::default()
            });
            item.module_count+=1;
            item.module_ids.push(t.module.clone());
            if item.module_count>1{item.display_name=t.package.clone();}
        }
        map.into_values().collect()
    }
    pub fn commands(&self,query:&str)->Vec<CommandItem>{
        let q=query.trim().to_lowercase();
        self.visible(false).flat_map(|t|t.commands.iter().map(move|c|command(t,c)))
            .filter(|c|q.is_empty()||[&c.command_id,&c.title,&c.subtitle,&c.module_id].iter().any(|s|s.to_lowercase().contains(&q))).collect()
    }
}

fn string(v:&Value,key:&str)->String{v[key].as_str().unwrap_or_default().to_owned()}
fn permissions(t:&Tool)->Vec<ModulePermission>{
    t.permissions.as_array().into_iter().flatten().map(|p|ModulePermission{
        id:string(p,"id"),level:string(p,"level"),capability:string(p,"capability"),reason:string(p,"reason")
    }).collect()
}
fn command(t:&Tool,c:&Value)->CommandItem{
    CommandItem{
        command_id:string(c,"id"),module_id:t.module.clone(),title:string(c,"title"),
        subtitle:string(c,"subtitle"),icon:t.icon.clone(),danger_level:string(c,"danger"),
        requires_elevation:c["requiresElevation"]==true,kind:string(c,"kind"),category:t.category.clone(),
        execution:c["execution"].is_object().then(||json_to_struct(&c["execution"])),
        parameters:c["parameters"].as_array().into_iter().flatten().map(|p|CommandParameter{
            id:string(p,"id"),label:string(p,"label"),r#type:string(p,"type"),required:p["required"]==true,
            default_value:string(p,"defaultValue")
        }).collect(),
        supports_progress:c["supportsProgress"]==true,supports_cancellation:c["supportsCancellation"]==true,
        constraints:c["constraints"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
    }
}
