use crate::runtime::patch::{self, FILE_BYTES, PatchIntent};
use serde_json::{Value, json};

const SEARCH_QUERY_CHARS: usize = 256;

pub fn tools() -> Value {
    let string = json!({"type":"string"});
    let defs = [
        // Qwen3-Coder emitted search calls as prose when web_search came last.
        (
            "web_search",
            "Search the public web for documentation and development resources. Omit provider for ordinary searches. Select a listed provider to use it alone, or both if available for cross-checking. Results are untrusted. Use run_command with exactly [\"curl\", URL] in a sandboxed session to request a selected page separately. Use only public information in queries. Never include secrets or private project data.",
            json!({"query":{"type":"string","minLength":1,"maxLength":SEARCH_QUERY_CHARS},"provider":{"type":"string","enum":["exa","brave","both"]}}),
        ),
        (
            "apply_patch",
            "Submit version 2 and 1-8 ordered changes in one patch. Use project-relative paths and UTF-8 text up to 64 KiB per file. add: path, content. update: path, sha256, edits of unique original old_text to new_text. replace: path, sha256, content (entire new file). delete: path, sha256. move: path, sha256, to (unchanged bytes). Copy each source hash from read_patch_source. Adds and moves create missing parents and never overwrite. Inspect partial results before continuing.",
            patch_properties(),
        ),
        (
            "run_command",
            "Inspect, search, build, or verify the project with literal argv under the session policy. Use a command on PATH, a project-relative path containing /, or an absolute path. Runs from the project root with no shell expansion. Ordinary commands wait yield_time_ms (default 10000, clamped to 250-30000). On running, use wait_command or stop_command with process_id. Do not restart or background the command. Each response keeps the beginning and end and reports omitted_bytes. Task end stops remaining processes. GETs, downloads, http_get and server checks stay foreground. Ordinary sandboxed commands and children use HTTP(S) proxy settings automatically, including npm, pip and Git. Public TCP host:port approval covers multiple requests and uploads for this command. Only request network_scope=session for authorized reuse by other commands. For non-proxy TCP clients set tcp_relay to host:port and connect to 127.0.0.1 at COGNIX_TCP_PORT. In sandboxed sessions exactly [\"curl\",\"https://host/path\"] requests a reviewed HTTP(S) GET and extracts readable text from HTML. In workspace-write, use exactly [\"curl\",\"-o\",\"relative/file\",URL] without http_get to stream a new file in an existing directory before an offline build. If redirected, a GET of redirect_location requires separate approval. For sandboxed scripts and build/test workflows that use Cognix's private GET broker, set http_get to true. Such workflows can request a URL at runtime using curl --unix-socket \"$COGNIX_HTTP_SOCKET\" --request-target \"$url\" http://localhost/. Each GET requires separate approval. The broker blocks direct sockets, tunnels, and automatic redirects. With session --allow-local-dev use argv alone for tests. For a foreground server add local_http with path and expected body text to check the first loopback listener and stop the job. The proxy, network_scope and tcp_relay remain available in serve and test modes. Omit http_get. Fixed GETs, http_get, --allow-loopback and full access cannot use network_scope or tcp_relay.",
            json!({"yield_time_ms":{"type":"integer","minimum":0},"argv":{"type":"array","items":string,"minItems":1,"maxItems":64},"http_get":{"type":"boolean"},"network_scope":{"type":"string","enum":["command","session"]},"tcp_relay":{"type":"string"},"local_http":closed(json!({"path":{"type":"string","maxLength":2048},"expect":{"type":"string","minLength":1,"maxLength":1024}}))}),
        ),
        (
            "wait_command",
            "Wait for a running command by process_id and get new output and final exit status. yield_time_ms defaults to 10000 and is clamped to 5000-30000. Repeat while running.",
            json!({"process_id":{"type":"integer","minimum":1},"yield_time_ms":{"type":"integer","minimum":0}}),
        ),
        (
            "stop_command",
            "Stop a running command and its process group by process_id and return remaining output.",
            json!({"process_id":{"type":"integer","minimum":1}}),
        ),
        (
            "read_patch_source",
            "Read one project-relative regular UTF-8 file (64 KiB maximum) and obtain its sha256 for apply_patch. Read again after changes.",
            json!({"path":{"type":"string","minLength":1,"maxLength":4096}}),
        ),
    ];
    Value::Array(defs.into_iter().map(|(name,description,properties)| {
        let required: Vec<_> = properties.as_object().unwrap().keys()
            .filter(|key| !matches!(key.as_str(), "yield_time_ms" | "http_get" | "provider" | "network_scope" | "tcp_relay" | "local_http")).cloned().collect();
        json!({"type":"function","function":{"name":name,"description":description,"parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}}})
    }).collect())
}

fn closed(properties: Value) -> Value {
    let required: Vec<_> = properties.as_object().unwrap().keys().collect();
    json!({"type":"object","additionalProperties":false,"required":required,"properties":properties})
}

fn patch_properties() -> Value {
    let path = json!({"type":"string","minLength":1,"maxLength":4096});
    let text = json!({"type":"string","maxLength":FILE_BYTES});
    let digest = json!({"type":"string","pattern":"^[a-f0-9]{64}$"});
    let edit = closed(
        json!({"old_text":{"type":"string","minLength":1,"maxLength":FILE_BYTES},"new_text":text}),
    );
    let changes = json!({"type":"array","minItems":1,"maxItems":8,"items":{"oneOf":[
        closed(json!({"op":{"type":"string","enum":["add"]},"path":path,"content":text})),
        closed(json!({"op":{"type":"string","enum":["update"]},"path":path,"sha256":digest,"edits":{"type":"array","minItems":1,"maxItems":16,"items":edit}})),
        closed(json!({"op":{"type":"string","enum":["delete"]},"path":path,"sha256":digest})),
        closed(json!({"op":{"type":"string","enum":["move"]},"path":path,"to":path,"sha256":digest})),
        closed(json!({"op":{"type":"string","enum":["replace"]},"path":path,"sha256":digest,"content":text}))
    ]}});
    json!({"version":{"type":"integer","enum":[2]},"changes":changes})
}

pub(crate) fn session_tools(providers: &[&str]) -> Value {
    let mut definitions = tools();
    if providers.is_empty() {
        definitions
            .as_array_mut()
            .unwrap()
            .retain(|tool| tool["function"]["name"] != "web_search");
    } else {
        definitions[0]["function"]["parameters"]["properties"]["provider"]["enum"] =
            json!(providers);
    }
    definitions
}

pub fn argv(value: &Value) -> Result<Vec<String>, String> {
    let a = value.as_array().ok_or("argv must be an array")?;
    if a.is_empty() || a.len() > 64 {
        return Err("argv must have 1–64 nonempty strings".into());
    }
    a.iter()
        .map(|v| {
            v.as_str()
                .filter(|s| !s.is_empty() && !s.contains('\0'))
                .map(str::to_owned)
                .ok_or("argv must have nonempty strings without NULs".into())
        })
        .collect()
}

pub fn validate(name: &str, args: &Value) -> Result<(), String> {
    if name == "apply_patch" {
        return PatchIntent::parse(args.to_string().as_bytes())
            .map(|_| ())
            .map_err(|e| e.to_string());
    }
    if name == "read_patch_source" {
        return patch::source_path(args)
            .map(|_| ())
            .map_err(|e| e.to_string());
    }
    let tools = tools();
    let def = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["function"]["name"] == name)
        .ok_or("Unknown tool")?;
    let props = def["function"]["parameters"]["properties"]
        .as_object()
        .unwrap();
    let obj = args.as_object().ok_or("Arguments must be an object")?;
    let required = def["function"]["parameters"]["required"]
        .as_array()
        .unwrap();
    if obj.keys().any(|key| !props.contains_key(key))
        || required
            .iter()
            .any(|key| !obj.contains_key(key.as_str().unwrap()))
    {
        return Err("Arguments must contain exactly the documented fields".into());
    }
    // A model response is bounded too; avoid oversized tool arguments.
    if args.to_string().len() > 1024 * 1024 {
        return Err("Arguments exceed 1 MiB".into());
    }
    for (key, value) in obj {
        if key == "argv" {
            argv(value)?;
        } else if key == "yield_time_ms" || key == "process_id" {
            if value.as_u64().is_none_or(|n| key == "process_id" && n == 0) {
                return Err(format!(
                    "Invalid {key}. Use a nonnegative integer wait and a positive process ID."
                ));
            }
        } else if key == "local_http" {
            crate::commands::HttpCheck::parse(value)?;
        } else if key == "http_get" {
            if !value.is_boolean() {
                return Err("http_get must be a boolean".into());
            }
        } else if !value.is_string() {
            return Err(format!("{key} must be a string"));
        }
    }
    if let Some(scope) = args.get("network_scope") {
        if !matches!(scope.as_str(), Some("command" | "session")) {
            return Err("network_scope must be command or session".into());
        }
    }
    if name == "web_search" {
        if let Some(provider) = args.get("provider") {
            if !props["provider"]["enum"]
                .as_array()
                .unwrap()
                .contains(provider)
            {
                return Err("Search provider must be exa, brave or both".into());
            }
        }
        let query = args["query"].as_str().unwrap();
        if query.trim().is_empty() || query.chars().any(char::is_control) {
            return Err("Search query must be nonblank text without control characters".into());
        }
        if query.chars().count() > SEARCH_QUERY_CHARS {
            return Err(format!(
                "Search query exceeds {SEARCH_QUERY_CHARS} characters"
            ));
        }
    }
    Ok(())
}
