//! Build first-party metadata from the same checked-out manifests used by mobile.
use serde_json::{Value, json};
use std::{collections::HashSet, env, fs, path::{Path,PathBuf}};

fn read(path:&Path)->Value{
    println!("cargo:rerun-if-changed={}",path.display());
    let data=fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}. Check pinned tool submodules.",path.display()));
    serde_json::from_str(data.trim_start_matches('\u{feff}')).unwrap_or_else(|e| panic!("{}: {e}",path.display()))
}
fn main(){
    let root=Path::new("../../..");
    let mut records=read(Path::new("tools.json"));
    let mut ids=HashSet::new();
    let mut routes=HashSet::new();
    let mut actions=HashSet::new();
    for record in records.as_array_mut().unwrap(){
        let path=root.join(record["manifest"].as_str().unwrap());
        let tool=read(&path);
        let id=tool["toolId"].as_str().expect("toolId");
        assert_eq!(id,record["id"],"stale tool id");
        assert!(ids.insert(id.to_owned()),"duplicate tool {id}");
        let parent=path.parent().unwrap();
        let module=if parent.ends_with("ui"){parent.parent().unwrap()}else{parent};
        let commands=module.join("commands.index.json");
        let commands=if commands.exists(){read(&commands)["commands"].take()}else{tool["commands"].clone()};
        let mut normalized=vec![];
        for command in commands.as_array().expect("command index"){
            let key=command["id"].as_str().unwrap();
            assert!(actions.insert(key.to_owned()),"duplicate command {key}");
            normalized.push(json!({"id":key,"title":command["title"],"subtitle":command.get("subtitle").or(command.get("description")),
               "kind":command["kind"], "execution":command["execution"],"parameters":command["parameters"],
               "danger":command["dangerLevel"],"requiresElevation":command["requiresElevation"],
               "supportsProgress":command["supportsProgress"],"supportsCancellation":command["supportsCancellation"]}));
        }
        // Original C# commands.index.json only lists apply, revert, open, and logs.
        // Register the Rust-implemented read-only listing command if missing.
        if id == "adb-forwarder"
            && !normalized
                .iter()
                .any(|c| c["id"] == "adb-forwarder.portproxy.list")
        {
            let key = "adb-forwarder.portproxy.list";
            assert!(actions.insert(key.to_owned()), "duplicate command {key}");
            normalized.push(json!({
                "id": key,
                "title": "List Windows portproxy rules",
                "subtitle": "Read netsh interface portproxy state",
                "kind": "action",
                "execution": { "type": "module.execute" },
                "parameters": [],
                "danger": "",
                "requiresElevation": false,
                "supportsProgress": false,
                "supportsCancellation": false,
                "constraints": ["runsExternalProcesses"]
            }));
        }
        let mut pages=vec![];
        for route in tool["routes"].as_array().expect("routes"){
            let key=route["routeId"].as_str().unwrap();
            assert!(routes.insert((id.to_owned(),key.to_owned())),"duplicate {id}/{key}");
            let web=route["surface"]["kind"]=="web";
            pages.push(json!({"id":key,"surfaceId":route["surfaceId"],"title":route["title"],
                "kind":if web{"web"}else{"cpui"},
                "source":if web{route["surface"]["source"].as_str().unwrap()}else{""}}));
        }
        let primary=tool["primaryRouteId"].as_str().unwrap();
        assert!(routes.contains(&(id.to_owned(),primary.to_owned())),"{id}: missing {primary}");
        let schema=module.join("settings.schema.json");
        let meta=module.join("module.json");
        let module_json=if meta.exists(){read(&meta)}else{tool.clone()};
        let owner=tool["ownerModuleId"].as_str().unwrap_or(id);
        *record=json!({"id":id,"title":record["title"],"mac":record["mac"],"units":record["units"],
          "module":owner,"package":module_json["packageId"].as_str().unwrap_or(owner),
          "category":record["category"],"icon":tool["icon"].as_str().unwrap_or("tool"),
          "description":record["description"],"primary":primary,"pages":pages,
          "commands":normalized,"shortcuts":tool["shortcuts"],"hotkeys":module_json["hotkeys"],"activation":tool["activationUriPrefixes"],
          "schema":if schema.exists(){read(&schema)}else{json!({"type":"object","properties":{}})},
          "permissions":module_json["permissions"],"version":module_json["version"].as_str().unwrap_or("0.1.0")});
    }
    let dest=PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("catalog.json");
    fs::write(dest,serde_json::to_vec(&records).unwrap()).unwrap();
}
