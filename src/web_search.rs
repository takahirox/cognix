//! Interpret only the result fields from SearXNG's untrusted JSON response.
use crate::network::{BrokerResponse, Fetch};
use serde_json::{Value, json};
use std::collections::HashSet;

const MAX_RESULTS: usize = 5;
const MAX_URL_BYTES: usize = 1024;
// Leave room in the default session context for the selected page and a reply.
const MAX_SERIALIZED_RESULTS_BYTES: usize = 2560;

pub(crate) fn result(reply: BrokerResponse) -> Value {
    parse(&reply).unwrap_or_else(
        |error| json!({"status":"failed","executed":true,"http_status":reply.status,"error":error}),
    )
}

fn parse(reply: &BrokerResponse) -> Result<Value, &'static str> {
    if !(200..300).contains(&reply.status) {
        return Err(
            "SearXNG did not return search results. Check the endpoint, JSON access and service availability.",
        );
    }
    let payload: Value = serde_json::from_slice(&reply.body)
        .map_err(|_| "SearXNG did not return valid JSON. Check that JSON search is enabled")?;
    let items = payload["results"]
        .as_array()
        .ok_or("SearXNG response is missing its results array")?;
    let mut seen = HashSet::new();
    let entries = items
        .iter()
        .filter_map(|item| {
            let url = item["url"].as_str()?;
            if url.len() > MAX_URL_BYTES {
                return None;
            }
            // Fragments are local to browsers and the GET broker rejects them.
            let fetch = Fetch::parse(url.split('#').next()?).ok()?;
            if fetch.url().len() > MAX_URL_BYTES || !seen.insert(fetch.url().to_owned()) {
                return None;
            }
            let title = excerpt(item["title"].as_str().unwrap_or_default(), 160);
            let snippet = excerpt(item["content"].as_str().unwrap_or_default(), 320);
            Some(json!({"title":title,"url":fetch.url(),"snippet":snippet}))
        })
        .take(MAX_RESULTS);
    let mut results = Vec::new();
    let mut serialized_bytes = 2; // Array brackets.
    for entry in entries {
        // Tool results are serialized as JSON strings within the message history.
        let encoded = serde_json::to_string(&entry.to_string()).unwrap();
        serialized_bytes += encoded.len() - 2 + usize::from(!results.is_empty());
        if serialized_bytes > MAX_SERIALIZED_RESULTS_BYTES {
            break;
        }
        results.push(entry);
    }
    let engines_unavailable = payload["unresponsive_engines"]
        .as_array()
        .is_some_and(|engines| !engines.is_empty());
    Ok(
        json!({"executed":true,"untrusted":true,"http_status":reply.status,
        "results":results,"engines_unavailable":engines_unavailable}),
    )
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

    #[test]
    fn returns_only_bounded_deduplicated_http_results() {
        let mut items = vec![
            json!({"url":"file:///etc/hosts","title":"bad"}),
            json!({"url":"https://secret@docs.test/","title":"bad"}),
            json!({"url":"https://docs.test/".to_owned() + &"x".repeat(MAX_URL_BYTES),"title":"bad"}),
            json!({"url":"https://docs.test/#method","title":"Official docs","content":"Read\n the API","auto_approved":true}),
            json!({"url":"https://docs.test/#another","title":"Duplicate"}),
        ];
        items.extend((0..10).map(|n| {
            json!({"url":format!("https://docs.test/page/{n}"),
                   "title":"é".repeat(200),"content":"文".repeat(200)})
        }));
        let body = json!({"results":items,"unresponsive_engines":[["one","timeout"]]}).to_string();
        let res = result(BrokerResponse {
            status: 200,
            body: body.into_bytes(),
            location: None,
        });
        let results = res["results"].as_array().unwrap();
        assert_eq!(results.len(), MAX_RESULTS);
        assert_eq!(
            results[0],
            json!({"title":"Official docs","url":"https://docs.test/","snippet":"Read the API"})
        );
        assert_eq!(results[1]["title"].as_str().unwrap().len(), 160);
        assert_eq!(results[1]["snippet"].as_str().unwrap().len(), 318);
        assert_eq!(res["untrusted"], true);
        assert_eq!(res["engines_unavailable"], true);
    }

    #[test]
    fn errors_never_echo_the_provider_body_or_redirect() {
        for (status, body) in [
            (200, b"<html>secret</html>".as_slice()),
            (200, br#"{"result":"secret"}"#),
            (403, b"secret"),
            (302, b"secret"),
        ] {
            let res = result(BrokerResponse {
                status,
                body: body.to_vec(),
                location: Some(Fetch::parse("https://docs.test/secret").unwrap()),
            });
            assert_eq!(res["status"], "failed");
            assert_eq!(res["http_status"], status);
            assert!(!res.to_string().contains("secret"));
        }
    }
}
