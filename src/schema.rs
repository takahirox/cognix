use crate::runtime::patch::PatchIntent;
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
            "Submit version 2 and one or more ordered changes in one patch. Use project-relative paths and UTF-8 text. add: path, content. update: path, edits matching each old_text exactly once in the current file and replacing it with new_text. replace: path, content (entire new file). delete: path. move: path, to (unchanged bytes). Adds and moves create missing parents and never overwrite. Inspect partial results before continuing.",
            patch_properties(),
        ),
        (
            "run_command",
            concat!(
                "Inspect, search, build or verify the project with literal argv from the project root without shell expansion. Use PATH, a relative path with /, or an absolute path. ",
                "Use sandbox_permissions=require_escalated sparingly to request one run outside the sandbox for GUI apps, browsers, or important commands that fail because of the sandbox. Give a short justification and omit http_get, network_scope, tcp_relay and local_http. Never retry a refused action. ",
                "Ordinary commands wait yield_time_ms (default 10000, clamped to 250-30000). If running, use wait_command or stop_command with process_id. Never restart or background it. Output keeps both ends with omitted_bytes. Task end stops remaining jobs. GETs, downloads, http_get and server checks stay foreground. ",
                "Ordinary sandboxed commands and children use HTTP(S) proxies automatically, including npm, pip and Git. Public TCP host:port approval covers multiple requests and uploads per command. Use network_scope=session only for authorized reuse. For raw TCP set tcp_relay to host:port and connect to 127.0.0.1 at COGNIX_TCP_PORT. ",
                "When sandboxed, exactly [\"curl\",URL] requests a reviewed HTTP(S) GET with HTML text extraction. In workspace-write use exactly [\"curl\",\"-o\",\"relative/file\",URL] without http_get to stream a new file in an existing directory before an offline build. GET redirect_location separately. ",
                "For private broker GETs set http_get=true and use curl --unix-socket \"$COGNIX_HTTP_SOCKET\" --request-target \"$url\" http://localhost/. Each GET needs approval. No direct sockets, tunnels or automatic redirects. ",
                "With session --allow-local-dev omit http_get. Use argv alone for tests or add local_http with path and expected text to check the first loopback listener and stop the server. Both support the proxy, network_scope and tcp_relay. Fixed GETs, http_get, --allow-loopback and full access exclude network_scope and tcp_relay."
            ),
            json!({"sandbox_permissions":{"type":"string","enum":["use_default","require_escalated"]},"justification":{"type":"string"},"yield_time_ms":{"type":"integer","minimum":0},"argv":{"type":"array","items":string,"minItems":1,"maxItems":64},"http_get":{"type":"boolean"},"network_scope":{"type":"string","enum":["command","session"]},"tcp_relay":{"type":"string"},"local_http":closed(json!({"path":{"type":"string","maxLength":2048},"expect":{"type":"string","minLength":1,"maxLength":1024}}))}),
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
    ];
    Value::Array(defs.into_iter().map(|(name,description,properties)| {
        let required: Vec<_> = properties.as_object().unwrap().keys()
            .filter(|key| !matches!(key.as_str(), "yield_time_ms" | "http_get" | "provider" | "network_scope" | "tcp_relay" | "local_http" | "sandbox_permissions" | "justification")).cloned().collect();
        json!({"type":"function","function":{"name":name,"description":description,"parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}}})
    }).collect())
}

fn closed(properties: Value) -> Value {
    let required: Vec<_> = properties.as_object().unwrap().keys().collect();
    json!({"type":"object","additionalProperties":false,"required":required,"properties":properties})
}

fn patch_properties() -> Value {
    let path = json!({"type":"string","minLength":1,"maxLength":4096});
    let text = json!({"type":"string"});
    let edit = closed(json!({"old_text":{"type":"string","minLength":1},"new_text":text}));
    let changes = json!({"type":"array","minItems":1,"items":{"oneOf":[
        closed(json!({"op":{"type":"string","enum":["add"]},"path":path,"content":text})),
        closed(json!({"op":{"type":"string","enum":["update"]},"path":path,"edits":{"type":"array","minItems":1,"items":edit}})),
        closed(json!({"op":{"type":"string","enum":["delete"]},"path":path})),
        closed(json!({"op":{"type":"string","enum":["move"]},"path":path,"to":path})),
        closed(json!({"op":{"type":"string","enum":["replace"]},"path":path,"content":text}))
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
    if let Some(permissions) = args.get("sandbox_permissions") {
        match permissions.as_str() {
            Some("use_default") => {}
            Some("require_escalated") => {
                if args["justification"]
                    .as_str()
                    .is_none_or(|s| s.trim().is_empty())
                {
                    return Err("Provide a non-empty justification for require_escalated".into());
                }
            }
            _ => return Err("sandbox_permissions must be use_default or require_escalated".into()),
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
