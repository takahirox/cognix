//! Search request construction and normalization of untrusted result fields.
use crate::network::{BrokerResponse, Fetch};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::{PipeReader, Write},
};

const MAX_RESULTS: usize = 5;
const MAX_URL_BYTES: usize = 1024;
// Leave room in the default session context for the selected page and a reply.
const MAX_SERIALIZED_RESULTS_BYTES: usize = 2560;

const BRAVE_ENDPOINT: &str = "https://api.search.brave.com/res/v1/web/search";
const MISSING_KEY: &str =
    "Brave Search is disabled. Set brave_api_key in ~/.cognix/config.toml or BRAVE_SEARCH_API_KEY";
const INVALID_KEY: &str =
    "Invalid or inactive Brave Search API key. Check brave_api_key or BRAVE_SEARCH_API_KEY";

// Keep credentials out of argv, the environment and action plans. Bound the
// entire header below PIPE_BUF so the write cannot wait on the child.
pub(crate) fn brave_header(fetch: &Fetch, key: Option<&str>) -> Result<PipeReader, String> {
    let key = validate_key(key)?;
    let endpoint = fetch.url().split_once('?').map(|(url, _)| url);
    let official = endpoint == Some(BRAVE_ENDPOINT);
    #[cfg(test)]
    let official = official || fetch.url().starts_with("http://127.0.0.1:");
    if !official {
        return Err("Refusing to send a Brave key to a different endpoint".into());
    }
    let (reader, mut writer) = std::io::pipe().map_err(|e| e.to_string())?;
    writeln!(writer, "X-Subscription-Token: {key}").map_err(|e| e.to_string())?;
    Ok(reader)
}

pub(crate) fn validate_key(key: Option<&str>) -> Result<&str, &'static str> {
    match key {
        None | Some("") => Err(MISSING_KEY),
        Some(key) if key.len() <= 480 && key.bytes().all(|b| b.is_ascii_graphic()) => Ok(key),
        _ => Err(INVALID_KEY),
    }
}

pub(crate) fn request(endpoint: Option<&str>, query: &str) -> Result<Fetch, String> {
    Fetch::parse(endpoint.unwrap_or(BRAVE_ENDPOINT))?
        .with_query_pairs(&[("q", query), ("text_decorations", "false")])
        .ok_or_else(|| "Search endpoint must not contain query parameters".into())
}

pub(crate) fn result(reply: BrokerResponse, key: Option<&str>) -> Value {
    match parse_response(&reply, key) {
        Ok(results) => json!({"executed":true,"untrusted":true,"http_status":reply.status,
            "results":results}),
        Err(error) => {
            json!({"status":"failed","executed":true,"http_status":reply.status,"error":error})
        }
    }
}

fn parse_response(reply: &BrokerResponse, key: Option<&str>) -> Result<Vec<Value>, &'static str> {
    match reply.status {
        200..=299 => parse_brave(&reply.body, key.ok_or(MISSING_KEY)?),
        401 | 403 => Err(INVALID_KEY),
        422 => {
            let error = serde_json::from_slice::<Value>(&reply.body).unwrap_or_default();
            if error["error"]["code"] == "SUBSCRIPTION_TOKEN_INVALID" {
                return Err(INVALID_KEY);
            }
            Err("Brave rejected the request. Check your Brave API key and query")
        }
        451 => Err("Search provider denied access"),
        429 => Err("Search provider rate limit reached"),
        300..=399 => Err("Search provider returned an unexpected redirect"),
        _ => Err("Search provider did not return results. Check endpoint and service availability"),
    }
}

fn parse_brave(body: &[u8], key: &str) -> Result<Vec<Value>, &'static str> {
    let payload: Value =
        serde_json::from_slice(body).map_err(|_| "Brave Search did not return valid JSON")?;
    let items = payload["web"]["results"]
        .as_array()
        .ok_or("Brave Search response is missing web.results")?;
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    let mut serialized_bytes = 2; // Array brackets.
    for item in items {
        let Some(raw_url) = item["url"].as_str() else {
            continue;
        };
        let title = item["title"].as_str().unwrap_or_default();
        let snippet = item["description"].as_str().unwrap_or_default();
        // Discard reflected credentials before truncating or canonicalizing any field.
        if raw_url.len() > MAX_URL_BYTES
            || [title, raw_url, snippet].iter().any(|s| s.contains(key))
        {
            continue;
        }
        // Fragments are local to browsers and the GET broker rejects them.
        let url = raw_url.split_once('#').map_or(raw_url, |(url, _)| url);
        let Ok(fetch) = Fetch::parse(url) else {
            continue;
        };
        let url = fetch.url();
        if url.len() > MAX_URL_BYTES || seen.contains(url) {
            continue;
        }
        let title = excerpt(title, 160);
        let snippet = excerpt(snippet, 320);
        let entry = json!({"title":title,"url":url,"snippet":snippet});
        // Tool results are serialized as JSON strings within the message history.
        let encoded = serde_json::to_string(&entry.to_string()).unwrap();
        let entry_bytes = encoded.len() - 2 + usize::from(!results.is_empty());
        if serialized_bytes + entry_bytes > MAX_SERIALIZED_RESULTS_BYTES {
            continue;
        }
        serialized_bytes += entry_bytes;
        seen.insert(url.to_owned());
        results.push(entry);
        if results.len() == MAX_RESULTS {
            break;
        }
    }
    Ok(results)
}

fn excerpt(text: &str, limit: usize) -> String {
    let mut result = String::new();
    for word in text.split_whitespace() {
        if !result.is_empty() {
            result.push(' ');
        }
        for ch in word.chars().filter(|&ch| !ch.is_control()) {
            if result.len() + ch.len_utf8() > limit {
                return result.trim_end().to_owned();
            }
            result.push(ch);
        }
        if result.len() == limit {
            break;
        }
    }
    result.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(status: u16, body: &str) -> Value {
        result(
            BrokerResponse {
                status,
                body: body.as_bytes().to_vec(),
                location: None,
            },
            Some("fixture-key"),
        )
    }

    #[test]
    fn direct_search_encodes_the_query_for_one_fixed_destination() {
        assert_eq!(
            request(None, "Rust & C++ #réf").unwrap().url(),
            format!("{BRAVE_ENDPOINT}?q=Rust+%26+C%2B%2B+%23r%C3%A9f&text_decorations=false")
        );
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
        let result = response(200, &body);
        let results = result["results"].as_array().unwrap();
        // Escaping these titles and snippets twice leaves room for one entry.
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["title"].as_str().unwrap().len(), 160);
        assert_eq!(results[0]["snippet"].as_str().unwrap().len(), 320);
        assert!(
            serde_json::to_string(&result["results"].to_string())
                .unwrap()
                .len()
                - 2
                <= MAX_SERIALIZED_RESULTS_BYTES
        );
    }

    #[test]
    fn search_skips_oversized_entries_and_keeps_a_shorter_result_for_the_same_url() {
        let prefix = "https://docs.example.invalid/";
        let fragment = "#guide";
        let path = "x".repeat(MAX_URL_BYTES - prefix.len() - fragment.len() - 1);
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
        let result = response(200, &body);
        assert_eq!(
            result["results"],
            json!([{"title":"Widget guide","url":url,"snippet":""}])
        );
    }

    #[test]
    fn brave_search_rejects_unsafe_headers_and_non_api_destinations() {
        let fetch = request(None, "public docs").unwrap();
        assert!(brave_header(&fetch, Some("fixture-key")).is_ok());
        for key in ["", "bad\r\nHeader: value", &"a".repeat(500)] {
            assert!(brave_header(&fetch, Some(key)).is_err());
        }
        for endpoint in [
            "http://api.search.brave.com/res/v1/web/search",
            "https://api.search.brave.com/other",
            "https://api.search.brave.com.test/res/v1/web/search",
        ] {
            let fetch = request(Some(endpoint), "q").unwrap();
            assert!(brave_header(&fetch, Some("fixture-key")).is_err());
        }
    }

    #[test]
    fn brave_search_returns_only_bounded_deduplicated_http_results() {
        let mut items = vec![
            json!({"url":"https://docs.test/","description":"fixture-key"}),
            json!({"url":"file:///etc/hosts","title":"bad"}),
            json!({"url":"https://secret@docs.test/","title":"bad"}),
            json!({"url":"https://docs.test/".to_owned() + &"x".repeat(MAX_URL_BYTES),"title":"bad"}),
            json!({"url":"https://docs.test/#method","title":"Official docs","description":"Read\n the API","auto_approved":true}),
            json!({"url":"https://docs.test/#another","title":"Duplicate"}),
        ];
        items.extend((0..10).map(|n| {
            json!({"url":format!("https://docs.test/page/{n}"),
                   "title":"é".repeat(200),"description":"文".repeat(200)})
        }));
        let body = json!({"web":{"results":items}}).to_string();
        let res = response(200, &body);
        let results = res["results"].as_array().unwrap();
        assert_eq!(results.len(), MAX_RESULTS);
        assert_eq!(
            results[0],
            json!({"title":"Official docs","url":"https://docs.test/","snippet":"Read the API"})
        );
        assert_eq!(results[1]["title"].as_str().unwrap().len(), 160);
        assert_eq!(results[1]["snippet"].as_str().unwrap().len(), 318);
        assert_eq!(res["untrusted"], true);
        assert!(
            serde_json::to_string(&res["results"].to_string())
                .unwrap()
                .len()
                - 2
                <= MAX_SERIALIZED_RESULTS_BYTES
        );
    }

    #[test]
    fn errors_never_echo_the_provider_body_or_redirect() {
        for (status, body, reason) in [
            (200, "<html>secret</html>", "valid JSON"),
            (200, r#"{"result":"secret"}"#, "web.results"),
            (401, "secret", "API key"),
            (403, "secret", "API key"),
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
            let res = result(
                BrokerResponse {
                    status,
                    body: body.as_bytes().to_vec(),
                    location: Some(Fetch::parse("https://docs.test/secret").unwrap()),
                },
                Some("fixture-key"),
            );
            assert_eq!(res["status"], "failed");
            assert_eq!(res["http_status"], status);
            assert!(res["error"].as_str().unwrap().contains(reason));
            assert!(!res.to_string().contains("secret"));
        }
    }
}
