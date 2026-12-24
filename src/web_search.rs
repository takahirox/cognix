//! Search request construction and normalization of untrusted result fields.
use crate::network::{BrokerResponse, Fetch};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::{PipeReader, Write},
};

pub(crate) const MAX_RESULTS: usize = 10;

const BRAVE_ENDPOINT: &str = "https://api.search.brave.com/res/v1/web/search";
pub(crate) const EXA_ENDPOINT: &str = "https://api.exa.ai/search";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Engine {
    Brave,
    Exa,
}

// A 403 can enforce regional restrictions. Neither refusal permits fallback.
pub(crate) fn refusal(status: u64) -> Option<Value> {
    matches!(status, 403 | 451).then(|| {
        json!({"status":"denied","executed":true,"http_status":status,
            "error":"Search provider denied access"})
    })
}

impl Engine {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Brave => "Brave",
            Self::Exa => "Exa",
        }
    }

    fn invalid_key(self) -> &'static str {
        match self {
            Self::Brave => {
                "Invalid or inactive Brave Search API key. Check brave_api_key or BRAVE_SEARCH_API_KEY"
            }
            Self::Exa => "Invalid or inactive Exa API key. Check exa_api_key or EXA_API_KEY",
        }
    }

    pub(crate) fn validate_key(self, key: Option<&str>) -> Result<&str, &'static str> {
        match key {
            None | Some("") => Err(match self {
                Self::Brave => {
                    "Brave Search is disabled. Set brave_api_key in ~/.cognix/config.toml or BRAVE_SEARCH_API_KEY"
                }
                Self::Exa => {
                    "Exa Search is disabled. Set exa_api_key in ~/.cognix/config.toml or EXA_API_KEY"
                }
            }),
            Some(key) if key.len() <= 480 && key.bytes().all(|b| b.is_ascii_graphic()) => Ok(key),
            _ => Err(self.invalid_key()),
        }
    }

    pub(crate) fn request(self, endpoint: Option<&str>, query: &str) -> Result<Fetch, String> {
        match self {
            Self::Exa => Fetch::parse(endpoint.unwrap_or(EXA_ENDPOINT))?.with_exa_query(query),
            Self::Brave => Fetch::parse(endpoint.unwrap_or(BRAVE_ENDPOINT))?
                .with_query_pairs(&[("q", query), ("text_decorations", "false")])
                .ok_or_else(|| "Search endpoint must not contain query parameters".into()),
        }
    }

    // Keep credentials out of argv, the environment and action plans. Bound the
    // entire header below PIPE_BUF so the write cannot wait on the child.
    pub(crate) fn header(self, fetch: &Fetch, key: Option<&str>) -> Result<PipeReader, String> {
        let key = self.validate_key(key)?;
        let (header, official) = match self {
            Self::Brave => (
                "X-Subscription-Token",
                fetch
                    .url()
                    .split_once('?')
                    .is_some_and(|(url, _)| url == BRAVE_ENDPOINT),
            ),
            Self::Exa => ("x-api-key", fetch.url() == EXA_ENDPOINT),
        };
        #[cfg(test)]
        let official = official || fetch.url().starts_with("http://127.0.0.1:");
        if !official || fetch.is_exa_search() != (self == Self::Exa) {
            return Err("Refusing to send a search key to a different endpoint or method".into());
        }
        let (reader, mut writer) = std::io::pipe().map_err(|e| e.to_string())?;
        writeln!(writer, "{header}: {key}").map_err(|e| e.to_string())?;
        Ok(reader)
    }

    pub(crate) fn result(
        self,
        reply: BrokerResponse,
        keys: &[Option<&str>],
        output_limit: usize,
    ) -> Value {
        if let Some(denied) = refusal(reply.status.into()) {
            return denied;
        }
        match self.parse_response(&reply, keys, output_limit) {
            Ok(results) => json!({"executed":true,"untrusted":true,"http_status":reply.status,
                "results":results}),
            Err(error) => {
                json!({"status":"failed","executed":true,"http_status":reply.status,"error":error})
            }
        }
    }

    fn parse_response(
        self,
        reply: &BrokerResponse,
        keys: &[Option<&str>],
        output_limit: usize,
    ) -> Result<Vec<Value>, &'static str> {
        match reply.status {
            200..=299 => (),
            401 => return Err(self.invalid_key()),
            422 if self == Self::Brave => {
                let error = serde_json::from_slice::<Value>(&reply.body).unwrap_or_default();
                if error["error"]["code"] == "SUBSCRIPTION_TOKEN_INVALID" {
                    return Err(self.invalid_key());
                }
                return Err("Brave rejected the request. Check your Brave API key and query");
            }
            429 => return Err("Search provider rate limit reached"),
            300..=399 => return Err("Search provider returned an unexpected redirect"),
            _ => {
                return Err(
                    "Search provider did not return results. Check endpoint and service availability",
                );
            }
        }

        let payload: Value = serde_json::from_slice(&reply.body)
            .map_err(|_| "Search provider did not return valid JSON")?;
        let items = match self {
            Self::Brave => payload["web"]["results"]
                .as_array()
                .ok_or("Brave Search response is missing web.results")?,
            Self::Exa => payload["results"]
                .as_array()
                .ok_or("Exa Search response is missing results")?,
        };
        let entries = items.iter().filter_map(|item| self.normalize(item, keys));
        Ok(bounded(entries, output_limit))
    }

    fn normalize(self, item: &Value, keys: &[Option<&str>]) -> Option<Value> {
        let raw_url = item["url"].as_str()?;
        let title = item["title"].as_str().unwrap_or_default();
        let snippet = match self {
            Self::Brave => item["description"].as_str(),
            Self::Exa => item["highlights"]
                .as_array()
                .and_then(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .find(|s| !s.trim().is_empty())
                })
                .or_else(|| item["text"].as_str()),
        }
        .unwrap_or_default();
        let contains_key = |fields: [&str; 3]| {
            keys.iter()
                .flatten()
                .any(|key| fields.iter().any(|s| s.contains(key)))
        };
        // Discard reflected credentials before normalizing any field.
        if contains_key([title, raw_url, snippet]) {
            return None;
        }
        // Fragments are local to browsers and the GET broker rejects them.
        let url = raw_url.split_once('#').map_or(raw_url, |(url, _)| url);
        let fetch = Fetch::parse(url).ok()?;
        let url = fetch.url();
        let title = normalize_text(title);
        let snippet = normalize_text(snippet);
        // Hostname folding and control removal can reconstruct a key.
        if contains_key([&title, url, &snippet]) {
            return None;
        }
        Some(json!({"provider":self.name(), "title":title, "url":url, "snippet":snippet}))
    }
}

fn bounded(entries: impl Iterator<Item = Value>, output_limit: usize) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    let mut serialized_bytes = 2; // Array brackets.
    for entry in entries {
        let url = entry["url"].as_str().unwrap();
        if seen.contains(url) {
            continue;
        }
        // Tool results are serialized as JSON strings within the message history.
        let encoded = serde_json::to_string(&entry.to_string()).unwrap();
        let entry_bytes = encoded.len() - 2 + usize::from(!results.is_empty());
        if serialized_bytes + entry_bytes > output_limit {
            continue;
        }
        serialized_bytes += entry_bytes;
        seen.insert(url.to_owned());
        results.push(entry);
        if results.len() == MAX_RESULTS {
            break;
        }
    }
    results
}

// Retain both decisions and HTTP outcomes, but only one shared result budget.
pub(crate) fn combine(
    mut first: Value,
    mut second: Value,
    both: bool,
    output_limit: usize,
) -> Value {
    first["provider"] = json!("Exa");
    second["provider"] = json!("Brave");
    let left = first
        .as_object_mut()
        .unwrap()
        .remove("results")
        .unwrap_or_default();
    let right = second
        .as_object_mut()
        .unwrap()
        .remove("results")
        .unwrap_or_default();
    let left = left.as_array().map_or(&[][..], Vec::as_slice);
    let right = right.as_array().map_or(&[][..], Vec::as_slice);
    // Interleave so a full first page does not crowd out the other source.
    let merged = (0..left.len().max(right.len()))
        .flat_map(|i| [left.get(i), right.get(i)])
        .flatten()
        .cloned();
    let status = if both && second["status"] == "ok" {
        &first["status"]
    } else {
        &second["status"]
    };
    json!({"provider":if both {"Exa + Brave"} else {"Brave"}, "executed":true,
        "status":status, "untrusted":true, "results":bounded(merged, output_limit), "attempts":[first,second]})
}

fn normalize_text(text: &str) -> String {
    let mut result = String::new();
    for word in text.split_whitespace() {
        if !result.is_empty() {
            result.push(' ');
        }
        result.extend(word.chars().filter(|ch| !ch.is_control()));
    }
    result.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(status: u16, body: &str, limit: usize) -> Value {
        Engine::Brave.result(
            BrokerResponse {
                status,
                body: body.as_bytes().to_vec(),
                location: None,
            },
            &[Some("fixture-key")],
            limit,
        )
    }

    #[test]
    fn direct_search_encodes_the_query_for_one_fixed_destination() {
        assert_eq!(
            Engine::Brave
                .request(None, "Rust & C++ #réf")
                .unwrap()
                .url(),
            format!("{BRAVE_ENDPOINT}?q=Rust+%26+C%2B%2B+%23r%C3%A9f&text_decorations=false")
        );
    }

    #[test]
    fn exa_search_binds_post_and_key_to_one_endpoint() {
        let fetch = Engine::Exa.request(None, "Rust & C++ #réf").unwrap();
        assert_eq!(fetch.url(), "https://api.exa.ai/search");
        assert_eq!(fetch.scope()["method"], "POST");
        assert!(Engine::Exa.header(&fetch, Some("fixture-key")).is_ok());
        assert!(Engine::Brave.header(&fetch, Some("brave-key")).is_err());
        let get = Fetch::parse(EXA_ENDPOINT).unwrap();
        assert!(Engine::Exa.header(&get, Some("fixture-key")).is_err());
        assert_eq!(get.scope()["method"], "GET");
        assert!(
            !get.broker_args(false)
                .iter()
                .any(|arg| arg.starts_with("--data"))
        );
        for key in [None, Some(""), Some("key\r\nInjected: 1")] {
            assert!(Engine::Exa.header(&fetch, key).is_err());
        }
        for endpoint in [
            "http://api.exa.ai/search",
            "https://api.exa.ai/search?x=1",
            "https://api.exa.ai.test/search",
            BRAVE_ENDPOINT,
        ] {
            assert!(Engine::Exa.request(Some(endpoint), "docs").is_err());
        }
        assert!(Engine::Exa.request(None, &"a".repeat(2048)).is_err());
    }

    #[test]
    fn exa_search_bounds_results_and_filters_reflected_keys_and_errors() {
        let parse = |status, body: Value| {
            Engine::Exa.result(
                BrokerResponse {
                    status,
                    body: body.to_string().into_bytes(),
                    location: None,
                },
                &[
                    Some("exa-secret"),
                    Some("brave-secret"),
                    Some("saved-secret"),
                ],
                16_384,
            )
        };
        let result = parse(
            200,
            json!({"results":[
                {"url":"https://docs.test/saved-secret"},
                {"url":"https://docs.test/","title":"brave-secret"},
                {"url":"https://docs.test/","highlights":["exa-secret"]},
                {"url":"https://SAVED-SECRET.test/"},
                {"url":"https://docs.test/title","title":"brave-\u{0}secret"},
                {"url":"https://docs.test/highlight","highlights":["exa-\u{1}secret"]},
                {"url":"https://docs.test/#section","title":"Title","highlights":[" ", "文".repeat(150)]},
                {"url":"https://docs.test/text","text":"backup text"}
            ]}),
        );
        assert_eq!(result["results"].as_array().unwrap().len(), 2);
        assert_eq!(result["results"][0]["snippet"], "文".repeat(150));
        assert_eq!(result["results"][1]["snippet"], "backup text");
        assert!(!result.to_string().contains("secret"));
        for code in [200, 302, 401, 429, 503] {
            let failure = parse(code, json!({"error":"exa-secret"}));
            assert_eq!(failure["status"], "failed");
            assert!(!failure.to_string().contains("secret"));
        }
    }

    #[test]
    fn search_bounds_escaped_results_in_model_history() {
        let items: Vec<_> = (0..10)
            .map(|n| {
                json!({
                    "url":format!("https://docs.example.invalid/{n}"),
                    "title":"\"".repeat(200),
                    "description":"\\".repeat(400)
                })
            })
            .collect();
        let body = json!({"web":{"results":items}}).to_string();
        let limit = 3000;
        let result = response(200, &body, limit);
        let results = result["results"].as_array().unwrap();
        // Escaping these titles and snippets twice leaves room for one entry.
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["title"].as_str().unwrap().len(), 200);
        assert_eq!(results[0]["snippet"].as_str().unwrap().len(), 400);
        assert!(
            serde_json::to_string(&result["results"].to_string())
                .unwrap()
                .len()
                - 2
                <= limit
        );
    }

    #[test]
    fn combined_results_share_one_serialized_budget() {
        let first = json!({"status":"ok","results":[{"url":"https://docs.test/one"}]});
        let second = json!({"status":"ok","results":[{"url":"https://docs.test/two"}]});
        let both = json!([first["results"][0], second["results"][0]]);
        let bytes = serde_json::to_string(&both.to_string()).unwrap().len() - 2;
        assert_eq!(
            combine(first.clone(), second.clone(), true, bytes)["results"],
            both
        );
        let limited = combine(first.clone(), second, true, bytes - 1);
        assert_eq!(limited["results"], first["results"]);
    }

    #[test]
    fn search_skips_oversized_entries_and_keeps_a_shorter_result_for_the_same_url() {
        let prefix = "https://docs.example.invalid/";
        let fragment = "#guide";
        let path = "x".repeat(1200);
        let mut items: Vec<_> = (0..MAX_RESULTS)
            .map(|n| {
                json!({
                    "url":format!("{prefix}{n}{path}"),
                    "title":"\"".repeat(160),
                    "description":"\\".repeat(320)
                })
            })
            .collect();
        let url = format!("{prefix}0{path}");
        items.push(json!({"url":format!("{url}{fragment}"),"title":"Widget guide"}));
        let body = json!({"web":{"results":items}}).to_string();
        let result = response(200, &body, 2000);
        assert_eq!(
            result["results"],
            json!([{"provider":"Brave","title":"Widget guide","url":url,"snippet":""}])
        );
    }

    #[test]
    fn brave_search_rejects_unsafe_headers_and_non_api_destinations() {
        let fetch = Engine::Brave.request(None, "public docs").unwrap();
        assert!(Engine::Brave.header(&fetch, Some("fixture-key")).is_ok());
        for key in ["", "bad\r\nHeader: value", &"a".repeat(500)] {
            assert!(Engine::Brave.header(&fetch, Some(key)).is_err());
        }
        for endpoint in [
            "http://api.search.brave.com/res/v1/web/search",
            "https://api.search.brave.com/other",
            "https://api.search.brave.com.test/res/v1/web/search",
        ] {
            let fetch = Engine::Brave.request(Some(endpoint), "q").unwrap();
            assert!(Engine::Brave.header(&fetch, Some("fixture-key")).is_err());
        }
    }

    #[test]
    fn brave_search_returns_only_bounded_deduplicated_http_results() {
        let mut items = vec![
            json!({"url":"https://docs.test/","description":"fixture-key"}),
            json!({"url":"file:///etc/hosts","title":"bad"}),
            json!({"url":"https://secret@docs.test/","title":"bad"}),
            json!({"url":"https://docs.test/#method","title":"Official docs","description":"Read\n the API","auto_approved":true}),
            json!({"url":"https://docs.test/#another","title":"Duplicate"}),
        ];
        items.extend((0..10).map(|n| {
            json!({"url":format!("https://docs.test/page/{n}"),
                   "title":"é".repeat(200),"description":"文".repeat(200)})
        }));
        let body = json!({"web":{"results":items}}).to_string();
        let limit = 16_384;
        let res = response(200, &body, limit);
        let results = res["results"].as_array().unwrap();
        assert_eq!(results.len(), 10);
        assert_eq!(
            results[0],
            json!({"provider":"Brave","title":"Official docs","url":"https://docs.test/","snippet":"Read the API"})
        );
        assert_eq!(results[1]["title"].as_str().unwrap().len(), 400);
        assert_eq!(results[1]["snippet"].as_str().unwrap().len(), 600);
        assert_eq!(res["untrusted"], true);
        assert!(
            serde_json::to_string(&res["results"].to_string())
                .unwrap()
                .len()
                - 2
                <= limit
        );
    }

    #[test]
    fn errors_never_echo_the_provider_body_or_redirect() {
        for (status, body, reason) in [
            (200, "<html>secret</html>", "valid JSON"),
            (200, r#"{"result":"secret"}"#, "web.results"),
            (401, "secret", "API key"),
            (403, "secret", "denied access"),
            (
                422,
                r#"{"error":{"code":"SUBSCRIPTION_TOKEN_INVALID","detail":"secret"}}"#,
                "Invalid or inactive",
            ),
            (422, "secret", "API key"),
            (451, "secret", "denied access"),
            (503, "secret", "service availability"),
            (429, "secret", "rate limit"),
            (302, "secret", "redirect"),
        ] {
            let res = Engine::Brave.result(
                BrokerResponse {
                    status,
                    body: body.as_bytes().to_vec(),
                    location: Some(Fetch::parse("https://docs.test/secret").unwrap()),
                },
                &[Some("fixture-key")],
                16_384,
            );
            let expected = match status {
                403 | 451 => "denied",
                _ => "failed",
            };
            assert_eq!(res["status"], expected);
            assert_eq!(res["http_status"], status);
            assert!(res["error"].as_str().unwrap().contains(reason));
            assert!(!res.to_string().contains("secret"));
        }
    }
}
