//! Search request construction and normalization of untrusted result fields.
use crate::network::{BrokerResponse, Fetch};
use scraper::{Html, Selector};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::HashSet,
    io::{PipeReader, Write},
    str::FromStr,
};

mod bing;
mod duckduckgo;
mod google;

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Engine {
    Brave,
    Google,
    Bing,
    DuckDuckGo,
}

impl FromStr for Engine {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "brave" => Ok(Self::Brave),
            "google" => Ok(Self::Google),
            "bing" => Ok(Self::Bing),
            "duckduckgo" => Ok(Self::DuckDuckGo),
            _ => Err("COGNIX_SEARCH_ENGINE must be brave, google, bing or duckduckgo"),
        }
    }
}

impl Engine {
    pub(crate) fn direct_restriction(self) -> Option<&'static str> {
        match self {
            Self::Brave | Self::Bing => None,
            Self::Google => Some(
                "Direct Google search is disabled. Automated access to its results page requires permission",
            ),
            Self::DuckDuckGo => Some(
                "Direct DuckDuckGo search is disabled. Permission to extract and reuse its HTML results has not been confirmed",
            ),
        }
    }

    pub(crate) fn request(self, endpoint: Option<&str>, query: &str) -> Result<Fetch, String> {
        let (default_endpoint, extra) = match self {
            Self::Brave => (BRAVE_ENDPOINT, Some(("text_decorations", "false"))),
            Self::Google => (google::ENDPOINT, Some(("hl", "en"))),
            Self::Bing => (bing::ENDPOINT, None),
            Self::DuckDuckGo => (duckduckgo::ENDPOINT, None),
        };
        let fetch = Fetch::parse(endpoint.unwrap_or(default_endpoint))?;
        let mut pairs = vec![("q", query)];
        pairs.extend(extra);
        fetch
            .with_query_pairs(&pairs)
            .ok_or_else(|| "Search endpoint must not contain query parameters".into())
    }

    pub(crate) fn result(self, reply: BrokerResponse, brave_key: Option<&str>) -> Value {
        let parse = || {
            match reply.status {
                200..=299 => (),
                401 | 403 if self == Self::Brave => return Err(INVALID_KEY),
                422 if self == Self::Brave => {
                    let error = serde_json::from_slice::<Value>(&reply.body).unwrap_or_default();
                    if error["error"]["code"] == "SUBSCRIPTION_TOKEN_INVALID" {
                        return Err(INVALID_KEY);
                    }
                    return Err("Brave rejected the request. Check your Brave API key and query");
                }
                401 | 403 | 451 => return Err("Search provider denied access"),
                429 => return Err("Search provider rate limit reached"),
                300..=399 => return Err("Search provider returned an unexpected redirect"),
                _ => {
                    return Err(
                        "Search provider did not return results. Check endpoint and service availability",
                    );
                }
            }
            let results = match self {
                Self::Brave => parse_brave(&reply.body, brave_key.ok_or(MISSING_KEY)?)?,
                Self::Google => google::parse(&reply.body)?,
                Self::Bing => bing::parse(&reply.body)?,
                Self::DuckDuckGo => duckduckgo::parse(&reply.body)?,
            };
            Ok(
                json!({"executed":true,"untrusted":true,"http_status":reply.status,
                "results":results}),
            )
        };
        parse().unwrap_or_else(|error| {
            json!({"status":"failed","executed":true,"http_status":reply.status,"error":error})
        })
    }
}

fn parse_brave(body: &[u8], key: &str) -> Result<Vec<Value>, &'static str> {
    let payload: Value =
        serde_json::from_slice(body).map_err(|_| "Brave Search did not return valid JSON")?;
    let items = payload["web"]["results"]
        .as_array()
        .ok_or("Brave Search response is missing web.results")?;
    // Discard reflected credentials before truncating or canonicalizing any field.
    Ok(normalize(items.iter().filter_map(|item| {
        let title = item["title"].as_str().unwrap_or_default();
        let url = item["url"].as_str()?;
        let description = item["description"].as_str().unwrap_or_default();
        if [title, url, description].iter().any(|s| s.contains(key)) {
            return None;
        }
        Some((title, url, description))
    }))
    .unwrap_or_default())
}

fn normalize(
    items: impl Iterator<Item = (impl AsRef<str>, impl AsRef<str>, impl AsRef<str>)>,
) -> Option<Vec<Value>> {
    let mut entries = items
        .filter_map(|(title, url, snippet)| {
            let url = url.as_ref();
            if url.len() > MAX_URL_BYTES {
                return None;
            }
            // Fragments are local to browsers and the GET broker rejects them.
            let fetch = Fetch::parse(url.split('#').next()?).ok()?;
            if fetch.url().len() > MAX_URL_BYTES {
                return None;
            }
            Some((title, fetch, snippet))
        })
        .peekable();
    entries.peek()?;
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    let mut serialized_bytes = 2; // Array brackets.
    for (title, fetch, snippet) in entries {
        let url = fetch.url();
        if seen.contains(url) {
            continue;
        }
        let title = excerpt(title.as_ref(), 160);
        let snippet = excerpt(snippet.as_ref(), 320);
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
    Some(results)
}

struct Markup {
    cards: &'static str,
    link: &'static str,
    title: &'static str,
    snippet: &'static str,
    challenge: &'static str,
    empty: &'static str,
    empty_text: &'static str,
}

impl Markup {
    fn parse(
        &self,
        body: &[u8],
        destination: impl Fn(&str) -> Option<Cow<'_, str>>,
    ) -> Result<Vec<Value>, &'static str> {
        let malformed = "Search provider returned an unrecognized results page";
        let page = Html::parse_document(std::str::from_utf8(body).map_err(|_| malformed)?);
        let selector = |pattern| Selector::parse(pattern).expect("fixed search selector");
        if page.select(&selector(self.challenge)).next().is_some() {
            return Err("Search provider returned an access challenge");
        }
        let cards = selector(self.cards);
        let link = selector(self.link);
        let title = selector(self.title);
        let snippet = selector(self.snippet);
        let mut matches = page.select(&cards).peekable();
        if matches.peek().is_none()
            && page
                .select(&selector(self.empty))
                .any(|element| element.text().collect::<String>().contains(self.empty_text))
        {
            return Ok(Vec::new());
        }
        normalize(matches.filter_map(|card| {
            let link = card.select(&link).next()?;
            let url = destination(link.attr("href")?)?;
            let title: String = card.select(&title).next()?.text().collect();
            if !title
                .chars()
                .any(|ch| !ch.is_whitespace() && !ch.is_control())
            {
                return None;
            }
            let snippet = card
                .select(&snippet)
                .next()
                .map(|element| element.text().collect::<String>())
                .unwrap_or_default();
            Some((title, url, snippet))
        }))
        .ok_or(malformed)
    }
}

// Decode only known search-provider wrappers. Ordinary result links still go
// through Fetch validation, and no wrapper is followed over the network.
fn query_value(href: &str, key: &str) -> Option<String> {
    let suffix = href.split_once('?')?.1.split('#').next()?;
    let url = reqwest::Url::parse(&format!("https://example.invalid/?{suffix}")).ok()?;
    url.query_pairs()
        .find_map(|(name, value)| (name == key && !value.is_empty()).then(|| value.into_owned()))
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
pub(crate) const DIRECT_FIXTURES: [(Engine, &str, &str); 3] = [
    (
        Engine::Google,
        "google",
        include_str!("../tests/fixtures/web_search/google.html"),
    ),
    (
        Engine::Bing,
        "bing",
        include_str!("../tests/fixtures/web_search/bing.html"),
    ),
    (
        Engine::DuckDuckGo,
        "duckduckgo",
        include_str!("../tests/fixtures/web_search/duckduckgo.html"),
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn response(engine: Engine, status: u16, body: &str) -> Value {
        engine.result(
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
        for (engine, endpoint, extra) in [
            (Engine::Brave, BRAVE_ENDPOINT, "&text_decorations=false"),
            (Engine::Google, google::ENDPOINT, "&hl=en"),
            (Engine::Bing, bing::ENDPOINT, ""),
            (Engine::DuckDuckGo, duckduckgo::ENDPOINT, ""),
        ] {
            let query = "Rust & C++ #réf";
            assert_eq!(
                engine.request(None, query).unwrap().url(),
                format!("{endpoint}?q=Rust+%26+C%2B%2B+%23r%C3%A9f{extra}")
            );
        }
    }

    #[test]
    fn direct_search_returns_only_organic_results_with_valid_destinations() {
        for (engine, _, body) in DIRECT_FIXTURES {
            let result = response(engine, 200, body);
            assert_eq!(result["untrusted"], true, "{engine:?}: {result}");
            assert_eq!(
                result["results"],
                json!([
                    {"title":"Widget API & examples","url":"https://docs.example.invalid/reference","snippet":"Read the public reference."},
                    {"title":"Widget guide","url":"https://docs.example.invalid/guide","snippet":""},
                ]),
                "{engine:?}"
            );
        }
    }

    #[test]
    fn direct_search_bounds_escaped_results_in_model_history() {
        let mut body = String::from("<ol id='b_results'>");
        let title = "&quot;".repeat(200);
        let snippet = "\\".repeat(400);
        for n in 0..10 {
            body.push_str(&format!("<li class='b_algo'><h2><a href='https://docs.example.invalid/{n}'>{title}</a></h2><p class='b_lineclamp2'>{snippet}</p></li>"));
        }
        let result = response(Engine::Bing, 200, &body);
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
    fn bing_search_keeps_later_results_after_oversized_entries() {
        let mut body = String::from("<ol id='b_results'>");
        let long_path = "x".repeat(MAX_URL_BYTES - "https://docs.example.invalid/0".len());
        let title = "&quot;".repeat(160);
        let snippet = "\\".repeat(320);
        for n in 0..MAX_RESULTS {
            body.push_str(&format!("<li class='b_algo'><h2><a href='https://docs.example.invalid/{n}{long_path}'>{title}</a></h2><p class='b_lineclamp2'>{snippet}</p></li>"));
        }
        body.push_str("<li class='b_algo'><h2><a href='https://docs.example.invalid/guide'>Widget guide</a></h2></li></ol>");

        let result = response(Engine::Bing, 200, &body);
        assert_eq!(
            result["results"],
            json!([{"title":"Widget guide","url":"https://docs.example.invalid/guide","snippet":""}])
        );
    }

    #[test]
    fn bing_search_keeps_a_shorter_result_for_the_same_url() {
        let url_prefix = "https://docs.example.invalid/";
        let fragment = "#guide";
        let path = "x".repeat(MAX_URL_BYTES - url_prefix.len() - fragment.len());
        let url = format!("{url_prefix}{path}");
        let title = "&quot;".repeat(160);
        let snippet = "\\".repeat(320);
        let body = format!(
            "<ol id='b_results'>
                <li class='b_algo'><h2><a href='{url}'>{title}</a></h2>
                    <p class='b_lineclamp2'>{snippet}</p></li>
                <li class='b_algo'><h2><a href='{url}{fragment}'>Widget guide</a></h2></li>
            </ol>"
        );

        let result = response(Engine::Bing, 200, &body);
        assert_eq!(
            result["results"],
            json!([{"title":"Widget guide","url":url,"snippet":""}])
        );
    }

    #[test]
    fn direct_search_distinguishes_empty_malformed_and_challenge_responses() {
        for (engine, empty, malformed, challenge) in [
            (
                Engine::Google,
                "<div id='topstuff'>Your search did not match any documents.</div>",
                "<div id='search'><div class='g'><h3>Unusable</h3></div></div>",
                "<form id='captcha-form' action='/sorry/index'>Provider text</form>",
            ),
            (
                Engine::Bing,
                "<ol id='b_results'><li class='b_no'>There are no results for this query.</li></ol>",
                "<ol id='b_results'><li class='b_algo'><h2>Unusable</h2></li></ol>",
                "<div id='b_captcha'>Provider text</div>",
            ),
            (
                Engine::DuckDuckGo,
                "<div id='links'><div class='result result--no-result'>No results found.</div></div>",
                "<div id='links'><div class='result'><a class='result__a'>Unusable</a></div></div>",
                "<form id='challenge-form' action='//duckduckgo.com/anomaly.js'>Provider text</form>",
            ),
        ] {
            let result = response(engine, 200, empty);
            assert_eq!(result["results"], json!([]), "{engine:?}: {result}");
            let result = response(engine, 200, malformed);
            assert_eq!(result["status"], "failed");
            assert!(result["error"].as_str().unwrap().contains("unrecognized"));
            let success = DIRECT_FIXTURES
                .iter()
                .find(|fixture| fixture.0 == engine)
                .unwrap()
                .2;
            let result = response(engine, 200, &format!("{challenge}{success}"));
            assert_eq!(result["status"], "failed");
            assert!(result["error"].as_str().unwrap().contains("challenge"));
            assert!(!result.to_string().contains("Provider text"));
        }
    }

    #[test]
    fn direct_search_distinguishes_http_failures_without_returning_the_body() {
        for (status, reason) in [
            (302, "redirect"),
            (403, "denied access"),
            (429, "rate limit"),
            (503, "service availability"),
        ] {
            let result = response(Engine::Google, status, "Provider text");
            assert_eq!(result["status"], "failed");
            assert_eq!(result["http_status"], status);
            assert!(result["error"].as_str().unwrap().contains(reason));
            assert!(!result.to_string().contains("Provider text"));
        }
    }

    #[test]
    fn brave_search_rejects_unsafe_headers_and_non_api_destinations() {
        let fetch = Engine::Brave.request(None, "public docs").unwrap();
        assert!(brave_header(&fetch, Some("fixture-key")).is_ok());
        for key in ["", "bad\r\nHeader: value", &"a".repeat(500)] {
            assert!(brave_header(&fetch, Some(key)).is_err());
        }
        for endpoint in [
            "http://api.search.brave.com/res/v1/web/search",
            "https://api.search.brave.com/other",
            "https://api.search.brave.com.test/res/v1/web/search",
        ] {
            let fetch = Engine::Brave.request(Some(endpoint), "q").unwrap();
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
        let res = response(Engine::Brave, 200, &body);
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
            (429, "secret", "rate limit"),
            (302, "secret", "redirect"),
        ] {
            let res = Engine::Brave.result(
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
