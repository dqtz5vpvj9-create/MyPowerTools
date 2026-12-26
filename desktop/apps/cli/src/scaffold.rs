//! `mpt create tool` scaffolding aligned with `ToolScaffolder.cs` (no .NET runtime required).

use crate::args::{get_option, write_line_tolerant};
use crate::paths::make_absolute_lossy;
use crate::tools::{is_valid_scaffold_id, web_defaults};
use std::io::Write;
use std::path::Path;

/// Handles `mpt create tool --type web|dotnet|native|headless --id <id> --output <dir>`.
pub fn run_create<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let sub = args.first().map(String::as_str).unwrap_or("");
    if !sub.eq_ignore_ascii_case("tool") {
        write_line_tolerant(
            stderr,
            "Usage: mpt create tool --type web|dotnet|native|headless --id <id> --output <dir>",
        );
        return 2;
    }

    let tool_type = get_option(&args[1..], "--type")
        .unwrap_or("")
        .to_ascii_lowercase();
    let id = get_option(&args[1..], "--id").unwrap_or("");
    let output = get_option(&args[1..], "--output").unwrap_or("");

    match create_tool(&tool_type, id, Path::new(output)) {
        Ok(dir) => {
            write_line_tolerant(stdout, &dir.to_string_lossy());
            write_line_tolerant(
                stdout,
                &format!(
                    "Created {tool_type} tool '{id}'. Development mode allows dirty files and arbitrary branches."
                ),
            );
            0
        }
        Err((code, msg)) => {
            write_line_tolerant(stderr, &msg);
            code
        }
    }
}

/// Scaffolds a new external tool directory. Returns `(exit_code, message)` on failure.
pub fn create_tool(
    tool_type: &str,
    id: &str,
    output: &Path,
) -> Result<std::path::PathBuf, (i32, String)> {
    let normalized_type = tool_type.to_ascii_lowercase();
    if !matches!(
        normalized_type.as_str(),
        "web" | "dotnet" | "native" | "headless"
    ) || !is_valid_scaffold_id(id)
        || output.as_os_str().is_empty()
    {
        return Err((
            2,
            "create tool requires --type web|dotnet|native|headless, --id <id>, and --output <dir>."
                .to_owned(),
        ));
    }

    let dir = make_absolute_lossy(output);
    if dir.exists() {
        let non_empty = std::fs::read_dir(&dir)
            .map_err(|err| (1, format!("Cannot inspect output directory {}: {err}", dir.display())))?
            .next()
            .is_some();
        if non_empty {
            return Err((1, format!("Output directory is not empty: {}", dir.display())));
        }
    }

    std::fs::create_dir_all(&dir)
        .map_err(|err| (1, format!("Failed to create {}: {err}", dir.display())))?;

    for (rel, content) in template_files(&normalized_type, id) {
        let dest = dir.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| (1, format!("Failed to create {}: {err}", parent.display())))?;
        }
        std::fs::write(&dest, content)
            .map_err(|err| (1, format!("Failed to write {}: {err}", dest.display())))?;
    }

    Ok(dir)
}

fn template_files(tool_type: &str, id: &str) -> Vec<(String, String)> {
    let manifest_type = match tool_type {
        "web" => web_defaults::TOOL_TYPE.to_owned(),
        "dotnet" => "dotnet-surface".to_owned(),
        other => format!("{other}-tool"),
    };
    let surface_json = match tool_type {
        "web" => format!(
            r#"{{ "kind": "{}", "source": "http://127.0.0.1:43110/", "staticRoot": "web", "openExternal": {}, "allowedOrigins": ["http://127.0.0.1:43110"] }}"#,
            web_defaults::SURFACE_KIND,
            web_defaults::SURFACE_OPEN_EXTERNAL
        ),
        "dotnet" => r#"{ "kind": "dotnet", "assembly": "surface.dll", "type": "Legacy.ToolSurfaceFactory" }"#.to_owned(),
        "native" => r#"{ "kind": "native", "source": "runtime.py" }"#.to_owned(),
        _ => r#"{ "kind": "headless" }"#.to_owned(),
    };
    let runtime_json = match tool_type {
        "web" => r#"{ "transport": "loopback-http", "endpoint": "http://127.0.0.1:43110", "command": "python3", "args": ["serve.py"], "healthPath": "/api/status", "logsPath": "/api/logs", "timeoutMs": 5000 }"#,
        "native" | "headless" => r#"{ "transport": "stdio-jsonrpc", "command": "python3", "args": ["runtime.py"], "timeoutMs": 5000 }"#,
        _ => r#"{ "transport": "none" }"#,
    };

    let tool_json = format!(
        r#"{{
  "schemaVersion": "1.0",
  "version": "0.1.0",
  "toolId": "{id}",
  "ownerModuleId": "{id}",
  "title": "{id}",
  "description": "A MyPowerTools {manifest_type} created by mpt.",
  "icon": "{}",
  "category": "External tools",
  "type": "{manifest_type}",
  "availability": "{}",
  "primaryRouteId": "{}",
  "routes": [
    {{ "routeId": "{}", "surfaceId": "{id}.main", "title": "{}", "surface": {surface_json} }}
  ],
  "homeCard": {{ "summary": "Open {id}", "primaryActionLabel": "{}", "order": {} }},
  "runtime": {runtime_json},
  "settings": {{ "schema": "settings.schema.json", "values": "settings.json", "secrets": ["apiSecret"] }},
  "commands": [
    {{ "id": "{id}.health", "title": "Check health", "description": "Probe the configured runtime.", "method": "GET", "path": "/api/status" }},
    {{ "id": "{id}.refresh", "title": "Refresh", "description": "Refresh tool state.", "method": "POST", "path": "/api/refresh" }},
    {{ "id": "{id}.logs", "title": "Tail logs", "description": "Read recent runtime logs.", "method": "GET", "path": "/api/logs" }}
  ],
  "permissions": [],
  "development": {{ "loose": true, "autoRefresh": false }}
}}
"#,
        web_defaults::ICON,
        web_defaults::AVAILABILITY,
        web_defaults::PRIMARY_ROUTE_ID,
        web_defaults::PRIMARY_ROUTE_ID,
        web_defaults::ROUTE_TITLE,
        web_defaults::HOME_CARD_PRIMARY_ACTION_LABEL,
        web_defaults::HOME_CARD_ORDER,
    );

    let mut files = vec![
        ("tool.json".to_owned(), tool_json),
        (
            "settings.schema.json".to_owned(),
            r#"{ "$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object", "properties": { "endpoint": { "type": "string" }, "connectionTimeoutMs": { "type": "integer", "minimum": 100 }, "autoRefresh": { "type": "boolean" }, "apiSecret": { "type": "string", "x-mpt-secret": true } } }"#.to_owned(),
        ),
        (
            "settings.json".to_owned(),
            r#"{ "connectionTimeoutMs": 5000, "autoRefresh": true }"#.to_owned(),
        ),
        (
            "README.md".to_owned(),
            format!(
                "# {id}\n\nValidate with `mpt validate tool .`, place this directory inside your custom-tools folder, then run `mpt pack tool .`.\n"
            ),
        ),
    ];

    match tool_type {
        "web" => {
            files.push((
                "web/index.html".to_owned(),
                format!("<!doctype html><meta charset=\"utf-8\"><title>{id}</title><main><h1>{id}</h1></main>\n"),
            ));
            files.push((
                "serve.py".to_owned(),
                format!(
                    "from http.server import ThreadingHTTPServer, SimpleHTTPRequestHandler\nimport json\n\nclass Handler(SimpleHTTPRequestHandler):\n    def do_GET(self):\n        if self.path == '/api/status':\n            body = json.dumps({{'state': 'ready', 'summary': '{id} is running'}}).encode()\n            self.send_response(200)\n            self.send_header('Content-Type', 'application/json')\n            self.send_header('Content-Length', str(len(body)))\n            self.end_headers()\n            self.wfile.write(body)\n            return\n        super().do_GET()\n\nThreadingHTTPServer(('127.0.0.1', 43110), Handler).serve_forever()\n"
                ),
            ));
        }
        "native" | "headless" => {
            files.push((
                "runtime.py".to_owned(),
                format!(
                    "import json, sys, time\nseq = 0\nfor line in sys.stdin:\n    request = json.loads(line)\n    seq += 1\n    print(json.dumps({{'jsonrpc': '2.0', 'id': request.get('id'), 'result': {{'state': 'ready', 'tool': '{id}', 'eventSeq': seq, 'time': time.time()}}}}), flush=True)\n"
                ),
            ));
        }
        _ => {}
    }

    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{read_tool_manifest_file, validate_tool_manifest};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn creates_valid_web_and_native_tools_and_rejects_non_empty_dir() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("mpt-cli-scaffold-{}-{nanos}", std::process::id()));

        let web_dir = root.join("web-demo");
        create_tool("web", "demo.web", &web_dir).unwrap();
        let (web_manifest, _) = read_tool_manifest_file(&web_dir.join("tool.json"))
            .unwrap()
            .unwrap();
        assert!(validate_tool_manifest(&web_manifest).is_empty());

        let native_dir = root.join("native-demo");
        create_tool("native", "demo.native", &native_dir).unwrap();
        let (native_manifest, _) = read_tool_manifest_file(&native_dir.join("tool.json"))
            .unwrap()
            .unwrap();
        assert!(validate_tool_manifest(&native_manifest).is_empty());
        assert_eq!(native_manifest.runtime.unwrap().transport, "stdio-jsonrpc");

        let (code, _) = create_tool("web", "demo.web", &web_dir).unwrap_err();
        assert_eq!(code, 1);

        let (code, _) = create_tool("invalid", "Bad_Id", &root.join("x")).unwrap_err();
        assert_eq!(code, 2);

        let _ = std::fs::remove_dir_all(&root);
    }
}
